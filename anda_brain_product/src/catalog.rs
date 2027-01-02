//! Native claims mapped to verified Bot source records; never inferred from text.
use super::{
    Host,
    activity::{ActivityStore, MemorySource, SourceResolver},
};
use anda_core::{BoxError, Principal};
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct RecordQuery {
    pub cursor: Option<String>,
    pub limit: Option<usize>,
    /// Optional lifecycle state filter (e.g. `"active"`, `"superseded"`).
    #[serde(default)]
    pub state: Option<String>,
    /// Optional record kind filter (`"preference"` or `"other"`).
    #[serde(default)]
    pub kind: Option<String>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct MemoryRecordView {
    pub id: String,
    pub revision: String,
    pub text: String,
    #[serde(default = "other_kind")]
    pub kind: String,
    #[serde(default)]
    pub scope: serde_json::Value,
    pub effective_at: Option<String>,
    pub subject_label: String,
    pub predicate_label: String,
    pub object_label: String,
    /// The subject Concept, for opening its entity page.
    #[serde(default)]
    pub subject_id: Option<String>,
    /// The object Concept; none when the object is a literal value.
    #[serde(default)]
    pub object_id: Option<String>,
    pub about_owner: bool,
    pub stance: String,
    pub state: String,
    pub updated_at: Option<String>,
    pub sources: Vec<MemorySource>,
    pub sources_complete: bool,
    pub allowed_actions: Vec<String>,
}

fn other_kind() -> String {
    "other".into()
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct RecordPage {
    pub schema_version: u32,
    pub items: Vec<MemoryRecordView>,
    pub complete: bool,
    pub partial_reason: Option<String>,
}

pub async fn list(
    host: &Host,
    activity: &ActivityStore,
    caller: Principal,
    query: RecordQuery,
) -> Result<(RecordPage, Option<String>), BoxError> {
    const FILTER_SCAN_BUDGET: usize = 200;
    let limit = query.limit.unwrap_or(20);
    if !(1..=50).contains(&limit) {
        return Err("invalid_request".into());
    }
    let state_filter = match query.state.as_deref().map(str::trim) {
        Some(s) if s.is_empty() || s.len() > 64 || s.chars().any(char::is_control) => {
            return Err("invalid_request".into());
        }
        other => other.map(str::to_string),
    };
    let kind_filter = match query.kind.as_deref().map(str::trim) {
        Some("preference") => Some("preference"),
        Some("other") => Some("other"),
        Some(_) => return Err("invalid_request".into()),
        None => None,
    };
    let cursor = query
        .cursor
        .map(|c| c.parse::<u64>())
        .transpose()
        .map_err(|_| "invalid_cursor")?;
    let space = host.space().await?;
    let viewer = super::entity::viewer(&space, caller).await;
    let mut resolver = activity.source_resolver(caller);
    let mut items = Vec::new();
    let mut source_gap = false;
    let mut response_bytes = 1024; // Envelope, separators, reason and cursor.
    let mut size_limited = false;
    let mut scan_limited = false;
    let filtered = state_filter.is_some() || kind_filter.is_some();
    let mut batch_cursor = cursor;
    let mut next_cursor;
    let mut native_complete = true;
    let mut scanned = 0usize;
    loop {
        let fetch_limit = if filtered { 50 } else { limit };
        let native = space.product_records(batch_cursor, fetch_limit).await?;
        native_complete &= native.complete;
        next_cursor = native.next_cursor.map(|v| v.to_string());
        let batch_next = native.next_cursor;
        let mut stopped = false;
        let records_len = native.records.len();
        for (idx, record) in native.records.into_iter().enumerate() {
            if filtered && scanned >= FILTER_SCAN_BUDGET {
                let id = record.id.parse::<anda_cognitive_nexus::ElementId>()?;
                next_cursor = Some(id.seq.saturating_add(1).to_string());
                scan_limited = true;
                stopped = true;
                break;
            }
            scanned += 1;
            if let Some(expected_state) = state_filter.as_deref() {
                let effective_state = if record.storage_state == "active" {
                    record.status.as_str()
                } else {
                    record.storage_state.as_str()
                };
                if effective_state != expected_state {
                    continue;
                }
            }
            if let Some(expected_kind) = kind_filter {
                let predicate_label = record
                    .predicate
                    .rsplit('/')
                    .next()
                    .unwrap_or(&record.predicate);
                let effective_kind = if predicate_label == "prefers" {
                    "preference"
                } else {
                    "other"
                };
                if effective_kind != expected_kind {
                    continue;
                }
            }
            match project(record, &mut resolver, &viewer).await? {
                Some(mut record) => {
                    source_gap |= !record.sources_complete;
                    let size = compact_display(&mut record)?;
                    if response_bytes + size + 1 > 262_144 {
                        // Native cursors are exclusive Assertion sequence bounds.
                        // Resume at the first unreturned row, not after the batch.
                        let id = record.id.parse::<anda_cognitive_nexus::ElementId>()?;
                        next_cursor = Some(id.seq.saturating_add(1).to_string());
                        size_limited = true;
                        stopped = true;
                        break;
                    }
                    response_bytes += size + 1;
                    let last_id = record.id.clone();
                    items.push(record);
                    if filtered && items.len() == limit {
                        next_cursor = if idx + 1 < records_len || batch_next.is_some() {
                            let id = last_id.parse::<anda_cognitive_nexus::ElementId>()?;
                            Some(id.seq.to_string())
                        } else {
                            None
                        };
                        stopped = true;
                        break;
                    }
                }
                None => source_gap = true,
            }
        }
        if !filtered || stopped {
            break;
        }
        match batch_next {
            Some(next) if scanned >= FILTER_SCAN_BUDGET => {
                next_cursor = Some(next.to_string());
                scan_limited = true;
                break;
            }
            Some(next) => batch_cursor = Some(next),
            None => break,
        }
    }
    Ok((
        RecordPage {
            schema_version: 1,
            items,
            complete: native_complete
                && !source_gap
                && !size_limited
                && !scan_limited
                && next_cursor.is_none(),
            partial_reason: if size_limited {
                Some("response_size_limit".into())
            } else if scan_limited {
                Some("scan_limit".into())
            } else {
                source_gap.then(|| "source_provenance_incomplete".into())
            },
        },
        next_cursor,
    ))
}

pub async fn get(
    host: &Host,
    activity: &ActivityStore,
    caller: Principal,
    id: &str,
) -> Result<MemoryRecordView, BoxError> {
    get_with_resolver(host, &mut activity.source_resolver(caller), id).await
}

pub(crate) async fn get_with_resolver(
    host: &Host,
    resolver: &mut SourceResolver<'_>,
    id: &str,
) -> Result<MemoryRecordView, BoxError> {
    let space = host.space().await?;
    let viewer = super::entity::viewer(&space, resolver.caller()).await;
    get_in_space(&space, &viewer, resolver, id).await
}

pub(crate) async fn get_in_space(
    space: &anda_brain::space::Space,
    viewer: &super::entity::Viewer,
    resolver: &mut SourceResolver<'_>,
    id: &str,
) -> Result<MemoryRecordView, BoxError> {
    let id = id
        .parse::<anda_cognitive_nexus::ElementId>()
        .map_err(|_| "invalid_request")?;
    let record = space
        .product_record(&id.to_string())
        .await
        .map_err(|_| "not_found")?;
    let mut record = project(record, resolver, viewer)
        .await?
        .ok_or("not_found")?;
    compact_display(&mut record)?;
    Ok(record)
}

/// Checks whether `record` passes the caller's source-visibility policy,
/// short-circuiting as soon as the outcome is determined.
async fn resolve_record_sources(
    record: &anda_brain::product::MemoryRecord,
    resolver: &mut SourceResolver<'_>,
    viewer: &super::entity::Viewer,
    collect_sources: bool,
) -> Result<Option<(Vec<MemorySource>, bool)>, BoxError> {
    let caller = resolver.caller().to_string();
    let is_actor = record.actor_key.as_deref() == Some(caller.as_str());
    // A claim with no evidence at all names no caller's conversation: the
    // Brain's own statements (memory upgraded from KIP 1, Maintenance
    // conclusions) stay visible to the owner, read-only and unsourced.
    let unsourced = record.sources.is_empty()
        && (matches!(record.actor_key.as_deref(), Some("$self" | "$system"))
            || record
                .actor_id
                .as_ref()
                .is_some_and(|id| viewer.brain.contains(id)));
    if record.sources.is_empty() {
        let complete = record.sources_complete;
        if !complete && !unsourced && !is_actor {
            return Ok(None);
        }
        return Ok(Some((Vec::new(), complete)));
    }
    let can_be_complete = record.sources_complete && record.sources.len() <= 32;
    if !can_be_complete && !is_actor {
        return Ok(None);
    }
    let mut sources = Vec::new();
    let mut resolved_count = 0usize;
    let mut missed = !can_be_complete;
    for source in record.sources.iter().take(32) {
        if let Some(resolved) = resolver.resolve(source).await? {
            if missed {
                // Other legacy claims can only appear when their semantic
                // actor is this owner and none of their sources resolved. A
                // partial mixture must never expose a compound conclusion.
                return Ok(None);
            }
            resolved_count += 1;
            if collect_sources {
                sources.push(resolved);
            }
        } else {
            missed = true;
            if !is_actor || resolved_count > 0 {
                return Ok(None);
            }
        }
    }
    let complete = can_be_complete && resolved_count == record.sources.len();
    Ok(Some((sources, complete)))
}

/// Fast visibility check without constructing a `MemoryRecordView` or running
/// JSON size compaction.
pub(super) async fn is_visible(
    record: &anda_brain::product::MemoryRecord,
    resolver: &mut SourceResolver<'_>,
    viewer: &super::entity::Viewer,
) -> Result<bool, BoxError> {
    Ok(resolve_record_sources(record, resolver, viewer, false)
        .await?
        .is_some())
}

pub(super) async fn project(
    record: anda_brain::product::MemoryRecord,
    resolver: &mut SourceResolver<'_>,
    viewer: &super::entity::Viewer,
) -> Result<Option<MemoryRecordView>, BoxError> {
    let Some((sources, complete)) = resolve_record_sources(&record, resolver, viewer, true).await?
    else {
        return Ok(None);
    };
    let caller = resolver.caller().to_string();
    let subject_id = record.subject.get("id").and_then(serde_json::Value::as_str);
    let about_owner = (viewer.owner.is_some() && subject_id == viewer.owner.as_deref())
        || (record.actor_key.as_deref() == Some(&caller)
            && subject_id == record.actor_id.as_deref());
    let predicate_label = record
        .predicate
        .rsplit('/')
        .next()
        .unwrap_or(&record.predicate)
        .to_string();
    let mut allowed_actions = Vec::new();
    if complete {
        allowed_actions.push("delete".to_string());
        if record.storage_state == "active" {
            allowed_actions.push("suppress".into());
        }
        if record.actor_key.as_deref() == Some(&caller)
            && record.stance == "support"
            && record.status == "active"
            && record.storage_state == "active"
            && record.object.get("id").is_some()
        {
            // The owner's claim was wrong, or the world moved on.
            allowed_actions.push("correct".into());
            allowed_actions.push("world_change".into());
        }
        // Brain recorded what the source never said: recording repair
        // re-reads the cited source (Memory Interface `revise`).
        if record.stance == "support"
            && record.status == "active"
            && record.storage_state == "active"
            && !record.sources.is_empty()
        {
            allowed_actions.push("misrecorded".into());
        }
    }
    Ok(Some(MemoryRecordView {
        kind: if predicate_label == "prefers" {
            "preference"
        } else {
            "other"
        }
        .into(),
        scope: serde_json::json!({"subject":record.subject,"valid_from":record.valid_from,"valid_until":record.valid_until}),
        effective_at: record.valid_from,
        id: record.id,
        revision: record.revision.to_string(),
        text: record.text,
        subject_label: record.subject_label,
        predicate_label,
        object_label: record.object_label,
        subject_id: concept_id(&record.subject),
        object_id: concept_id(&record.object),
        about_owner,
        stance: record.stance,
        state: if record.storage_state == "active" {
            record.status
        } else {
            record.storage_state
        },
        updated_at: (!record.updated_at.is_empty()).then_some(record.updated_at),
        sources,
        sources_complete: complete,
        allowed_actions,
    }))
}

fn concept_id(endpoint: &serde_json::Value) -> Option<String> {
    endpoint
        .get("id")
        .and_then(serde_json::Value::as_str)
        .filter(|id| id.starts_with("C-"))
        .map(str::to_string)
}

/// Preserve record identity and provenance when a large source quote would
/// otherwise make its record disappear from every page.
pub(super) fn compact_display(record: &mut MemoryRecordView) -> Result<usize, BoxError> {
    let mut size = serde_json::to_vec(record)?.len();
    if size <= 131_072 {
        return Ok(size);
    }
    for source in &mut record.sources {
        if let Some(text) = &mut source.text
            && let Some((offset, _)) = text.char_indices().nth(256)
        {
            text.truncate(offset);
            source.text_truncated = true;
        }
    }
    size = serde_json::to_vec(record)?.len();
    if size > 131_072 {
        return Err("unsupported_scope".into());
    }
    Ok(size)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn oversized_record_keeps_identity_and_labels_with_shortened_source_quotes() {
        let mut record = MemoryRecordView {
            id: "A-1".into(),
            revision: "1".into(),
            text: "Owner prefers short releases".into(),
            kind: "preference".into(),
            scope: serde_json::json!({}),
            effective_at: None,
            subject_label: "Owner".into(),
            predicate_label: "prefers".into(),
            object_label: "short releases".into(),
            subject_id: None,
            object_id: None,
            about_owner: true,
            stance: "support".into(),
            state: "active".into(),
            updated_at: None,
            sources: (0..32)
                .map(|index| MemorySource {
                    kind: "conversation".into(),
                    conversation: Some("1".into()),
                    index: Some(index.to_string()),
                    role: "user".into(),
                    text: Some("中".repeat(4096)),
                    text_truncated: false,
                    source: "cli".into(),
                })
                .collect(),
            sources_complete: true,
            allowed_actions: vec!["delete".into()],
        };
        assert!(serde_json::to_vec(&record).unwrap().len() > 131_072);
        compact_display(&mut record).unwrap();
        assert!(serde_json::to_vec(&record).unwrap().len() <= 131_072);
        assert_eq!(record.sources.len(), 32);
        assert!(record.sources.iter().all(|source| source.text_truncated));
        assert_eq!(record.object_label, "short releases");
        assert!(record.sources_complete);
    }
}
