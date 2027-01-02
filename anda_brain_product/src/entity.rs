//! Entity pages: one Concept's claims, newest first, a bounded page at a time.
//!
//! A claim is shown only when it passes the record list's source check, so an
//! entity page never names, counts or links what that check hides. Belief
//! status comes from the standard recall policy, never from mere Proposition
//! existence.
use super::{
    Host,
    activity::{ActivityStore, SourceResolver},
    catalog::{self, MemoryRecordView},
};
use anda_brain::space::Space;
use anda_core::{BoxError, Principal};
use anda_kip::{
    Command, Execution, ExecutionMode, Operation, OperationStatus, Request, Response,
    TopLevelStatus, parse_kip,
};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use std::{
    collections::{HashMap, HashSet},
    sync::LazyLock,
};

/// Rows read from the Nexus per query page.
const KIP_PAGE: usize = 50;
/// Claims inspected per request, visible or not.
const SCAN_BUDGET: usize = 200;
/// Claims inspected per search hit before it is treated as not visible.
const SEARCH_SCAN_BUDGET: usize = 40;
const SEARCH_HITS: usize = 20;
const SEARCH_RESULTS: usize = 10;
const RESPONSE_BUDGET: usize = 262_144;
/// Entity pages quote sources briefly; the record view has the full quote.
const QUOTE_CHARS: usize = 280;

const CLAIMS: &str = r#"FIND(?a.id, ?subject.id) WHERE {
  ?e CONCEPT {id: :id}
  ?p (?e, ?predicate, ?object)
  UNION {
    ?e CONCEPT {id: :id}
    ?p (?subject, ?predicate, ?e)
  }
  ?a ASSERTION {proposition: ?p}
}
ORDER BY ?a._system.created_at DESC, ?a.id DESC
LIMIT :limit"#;
const BELIEF: &str = r#"FIND(?b.status, ?b.explanation.excluded) WHERE { ?b BELIEF (id: :id) }
WITH EPISTEMIC {purpose: "answer_user", risk: "low", policy: "kip:memory-default"}"#;
const CONCEPT: &str =
    r#"FIND(?e.id, ?e.name, ?e.schema_ref, ?e.key) WHERE { ?e CONCEPT {id: :id} } LIMIT 1"#;
const OWNER: &str = r#"FIND(?e.id, ?e.name, ?e.schema_ref, ?e.key) WHERE { ?e {type: "Person", key: :key} } LIMIT 1"#;
const SEARCH: &str = "SEARCH CONCEPT :query LIMIT :limit";
const ACTOR: &str = r#"FIND(?e.id) WHERE { ?e {type: "Person", key: :key} } LIMIT 1"#;

static CLAIMS_AST: LazyLock<Command> =
    LazyLock::new(|| parse_kip(CLAIMS).expect("static CLAIMS KIP"));
static CLAIMS_CURSOR_AST: LazyLock<Command> =
    LazyLock::new(|| parse_kip(&format!("{CLAIMS} CURSOR :cursor")).expect("static CLAIMS cursor"));
static BELIEF_AST: LazyLock<Command> =
    LazyLock::new(|| parse_kip(BELIEF).expect("static BELIEF KIP"));
static CONCEPT_AST: LazyLock<Command> =
    LazyLock::new(|| parse_kip(CONCEPT).expect("static CONCEPT KIP"));
static OWNER_AST: LazyLock<Command> = LazyLock::new(|| parse_kip(OWNER).expect("static OWNER KIP"));
static SEARCH_AST: LazyLock<Command> =
    LazyLock::new(|| parse_kip(SEARCH).expect("static SEARCH KIP"));
static ACTOR_AST: LazyLock<Command> = LazyLock::new(|| parse_kip(ACTOR).expect("static ACTOR KIP"));

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct EntityQuery {
    /// A Concept id, or `$self` / `$system` for the Brain's own actors.
    /// Omitted, the page is about the caller.
    pub id: Option<String>,
    pub cursor: Option<String>,
    pub limit: Option<usize>,
    /// Optional lifecycle state filter (e.g. `"active"`).
    #[serde(default)]
    pub state: Option<String>,
    /// Optional edge direction filter (`"outgoing"` or `"incoming"`).
    #[serde(default)]
    pub direction: Option<String>,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct EntitySearchQuery {
    pub query: String,
    /// Optional Concept type local name filter (e.g. `"Person"`, `"Project"`).
    #[serde(default)]
    pub entity_type: Option<String>,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
pub struct EntityView {
    pub id: String,
    pub name: String,
    /// The local name of the Concept type, such as `Person`.
    #[serde(rename = "type")]
    pub type_name: String,
    pub about_owner: bool,
    /// `self` or `system` for the Brain's own actors, `$self` and `$system`.
    #[serde(default)]
    pub actor: Option<String>,
}

/// The other end of a claim. A literal value has no id.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct EntityLink {
    pub id: Option<String>,
    pub label: String,
}

/// The Proposition's projection under `kip:memory-default`. `excluded_reason`
/// says why this claim's own Assertion did not count, e.g.
/// `outside_valid_time` once a newer value took over.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct BeliefView {
    pub status: String,
    pub excluded_reason: Option<String>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct EntityClaim {
    /// `outgoing` when the entity is the subject, `incoming` when the object.
    pub direction: String,
    pub other: EntityLink,
    pub belief: Option<BeliefView>,
    pub record: MemoryRecordView,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct EntityPage {
    pub schema_version: u32,
    pub entity: EntityView,
    pub items: Vec<EntityClaim>,
    pub complete: bool,
    pub partial_reason: Option<String>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct EntitySearchPage {
    pub schema_version: u32,
    pub items: Vec<EntityView>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct EntityCursor {
    entity: String,
    /// The Nexus cursor of the query page to resume in; none for the first.
    kip: Option<String>,
    /// Rows of that query page already consumed.
    skip: usize,
}

/// A visible claim, with what its page needs from the native record.
struct ScannedClaim {
    proposition_id: String,
    /// The other end's id; none for a literal value.
    other_id: Option<String>,
    outgoing: bool,
    record: MemoryRecordView,
}

#[derive(Default)]
struct Scan {
    claims: Vec<ScannedClaim>,
    next: Option<EntityCursor>,
    hidden: bool,
    scan_limited: bool,
    size_limited: bool,
}

#[derive(Default)]
struct ClaimFilter {
    state: Option<String>,
    outgoing: Option<bool>,
}

pub async fn page(
    host: &Host,
    activity: &ActivityStore,
    caller: Principal,
    query: EntityQuery,
) -> Result<(EntityPage, Option<String>), BoxError> {
    let limit = query.limit.unwrap_or(20);
    if !(1..=50).contains(&limit) {
        return Err("invalid_request".into());
    }
    let filter = ClaimFilter {
        state: match query.state.as_deref().map(str::trim) {
            Some(s) if s.is_empty() || s.len() > 64 || s.chars().any(char::is_control) => {
                return Err("invalid_request".into());
            }
            other => other.map(str::to_string),
        },
        outgoing: match query.direction.as_deref().map(str::trim) {
            Some("outgoing") => Some(true),
            Some("incoming") => Some(false),
            Some(_) => return Err("invalid_request".into()),
            None => None,
        },
    };
    let space = host.space().await?;
    let (entity, viewer) = entity_and_viewer(&space, query.id.as_deref(), caller).await?;
    let entity = entity.ok_or("entity_not_found")?;
    let start = match &query.cursor {
        Some(text) => {
            let cursor: EntityCursor = serde_json::from_str(text).map_err(|_| "invalid_cursor")?;
            if cursor.entity != entity.id {
                return Err("invalid_cursor".into());
            }
            cursor
        }
        None => EntityCursor {
            entity: entity.id.clone(),
            kip: None,
            skip: 0,
        },
    };
    let mut resolver = activity.source_resolver(caller);
    let scan = scan(
        &space,
        &mut resolver,
        &viewer,
        start,
        limit,
        SCAN_BUDGET,
        &filter,
    )
    .await?;
    // Nothing the owner may see names this entity: say so without its name.
    // The caller and the Brain's own actors are known, so they open empty.
    // A filter that matches nothing must not hide an entity the owner can see.
    if query.cursor.is_none()
        && scan.claims.is_empty()
        && !entity.about_owner
        && entity.actor.is_none()
    {
        let filtered = filter.state.is_some() || filter.outgoing.is_some();
        let visible = filtered
            && !self::scan(
                &space,
                &mut resolver,
                &viewer,
                EntityCursor {
                    entity: entity.id.clone(),
                    kip: None,
                    skip: 0,
                },
                1,
                SCAN_BUDGET,
                &ClaimFilter::default(),
            )
            .await?
            .claims
            .is_empty();
        if !visible {
            return Err("entity_not_found".into());
        }
    }
    let propositions: Vec<String> = scan
        .claims
        .iter()
        .map(|claim| claim.proposition_id.clone())
        .collect::<HashSet<_>>()
        .into_iter()
        .collect();
    let beliefs = beliefs(&space, &propositions).await;
    let items = scan
        .claims
        .into_iter()
        .map(|claim| {
            // The record keeps the Assertion id its exclusions are keyed by.
            let belief = beliefs
                .get(&claim.proposition_id)
                .map(|(status, excluded)| BeliefView {
                    status: status.clone(),
                    excluded_reason: excluded.get(&claim.record.id).cloned(),
                });
            EntityClaim {
                direction: if claim.outgoing {
                    "outgoing"
                } else {
                    "incoming"
                }
                .into(),
                other: EntityLink {
                    id: claim.other_id,
                    label: if claim.outgoing {
                        claim.record.object_label.clone()
                    } else {
                        claim.record.subject_label.clone()
                    },
                },
                belief,
                record: claim.record,
            }
        })
        .collect();
    let next_cursor = scan.next.map(|c| serde_json::to_string(&c)).transpose()?;
    Ok((
        EntityPage {
            schema_version: 1,
            entity,
            items,
            complete: !scan.hidden && !scan.scan_limited && !scan.size_limited,
            partial_reason: if scan.size_limited {
                Some("response_size_limit".into())
            } else if scan.scan_limited {
                Some("scan_limit".into())
            } else {
                scan.hidden.then(|| "source_provenance_incomplete".into())
            },
        },
        next_cursor,
    ))
}

/// Keyword search over Concept names that returns only entities with at least
/// one claim the owner may see, and the owner's own entity.
pub async fn search(
    host: &Host,
    activity: &ActivityStore,
    caller: Principal,
    query: EntitySearchQuery,
) -> Result<EntitySearchPage, BoxError> {
    let text = query.query.trim();
    if text.is_empty() {
        return Err("invalid_request".into());
    }
    if text.len() > 8192 {
        return Err("payload_too_large".into());
    }
    let type_filter = match query.entity_type.as_deref().map(str::trim) {
        Some(t) if t.is_empty() || t.len() > 128 || t.chars().any(char::is_control) => {
            return Err("invalid_request".into());
        }
        other => other,
    };
    let space = host.space().await?;
    let caller_key = caller.to_string();
    let response = kip_ops(
        &space,
        vec![
            kip_op(
                &SEARCH_AST,
                Map::from_iter([
                    ("query".into(), text.into()),
                    ("limit".into(), SEARCH_HITS.into()),
                ]),
            ),
            actor_op(&caller_key),
            actor_op("$self"),
            actor_op("$system"),
        ],
        true,
    )
    .await?;
    let hits = succeeded(&response, 0)?
        .get("hits")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let viewer = viewer_from_response(&response, 1);
    let mut candidates = Vec::new();
    let mut seen_ids = HashSet::new();
    for hit in hits {
        let Some(entity) = hit.get("element").and_then(|e| view(e, caller)) else {
            continue;
        };
        if let Some(expected_type) = type_filter
            && !entity.type_name.eq_ignore_ascii_case(expected_type)
        {
            continue;
        }
        if seen_ids.insert(entity.id.clone()) {
            candidates.push(entity);
        }
    }
    // Batch the first `SEARCH_SCAN_BUDGET` claims of every non-owner candidate
    // into one KIP request instead of running up to 20 serial KIP queries.
    let probe_indices: Vec<usize> = candidates
        .iter()
        .enumerate()
        .filter_map(|(idx, entity)| (!entity.about_owner).then_some(idx))
        .collect();
    let mut probe_rows: HashMap<usize, Vec<Value>> = HashMap::new();
    if !probe_indices.is_empty() {
        let ops: Vec<Operation> = probe_indices
            .iter()
            .map(|&idx| {
                kip_op(
                    &CLAIMS_AST,
                    Map::from_iter([
                        ("id".into(), candidates[idx].id.clone().into()),
                        ("limit".into(), SEARCH_SCAN_BUDGET.into()),
                    ]),
                )
            })
            .collect();
        let batch = kip_ops(&space, ops, true).await?;
        for (op_idx, &cand_idx) in probe_indices.iter().enumerate() {
            let rows = succeeded(&batch, op_idx)?
                .as_array()
                .cloned()
                .unwrap_or_default();
            probe_rows.insert(cand_idx, rows);
        }
    }
    let mut resolver = activity.source_resolver(caller);
    let mut items = Vec::new();
    for (idx, entity) in candidates.into_iter().enumerate() {
        let visible = if entity.about_owner {
            true
        } else if let Some(rows) = probe_rows.get(&idx) {
            has_visible_claim(&space, &mut resolver, &viewer, rows).await?
        } else {
            false
        };
        if visible {
            items.push(entity);
            if items.len() == SEARCH_RESULTS {
                break;
            }
        }
    }
    Ok(EntitySearchPage {
        schema_version: 1,
        items,
    })
}

async fn has_visible_claim(
    space: &Space,
    resolver: &mut SourceResolver<'_>,
    viewer: &Viewer,
    rows: &[Value],
) -> Result<bool, BoxError> {
    let mut seen = HashSet::new();
    for row in rows.iter().take(SEARCH_SCAN_BUDGET) {
        let Some(id) = row.get(0).and_then(Value::as_str) else {
            continue;
        };
        let outgoing = row.get(1).is_none_or(Value::is_null);
        if !seen.insert((id.to_string(), outgoing)) {
            continue;
        }
        let Ok(native) = space.product_record(id).await else {
            continue;
        };
        if catalog::is_visible(&native, resolver, viewer).await? {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Collects up to `limit` visible claims from `start`, inspecting at most
/// `budget` rows, and returns where the next page resumes.
async fn scan(
    space: &Space,
    resolver: &mut SourceResolver<'_>,
    viewer: &Viewer,
    start: EntityCursor,
    limit: usize,
    budget: usize,
    filter: &ClaimFilter,
) -> Result<Scan, BoxError> {
    let mut result = Scan::default();
    let mut position = start;
    let mut seen = HashSet::new();
    let mut scanned = 0;
    let mut bytes = 1024; // Envelope, entity header, reason and cursor.
    loop {
        let op = if let Some(cursor) = &position.kip {
            kip_op(
                &CLAIMS_CURSOR_AST,
                Map::from_iter([
                    ("id".into(), position.entity.clone().into()),
                    ("limit".into(), KIP_PAGE.into()),
                    ("cursor".into(), cursor.clone().into()),
                ]),
            )
        } else {
            kip_op(
                &CLAIMS_AST,
                Map::from_iter([
                    ("id".into(), position.entity.clone().into()),
                    ("limit".into(), KIP_PAGE.into()),
                ]),
            )
        };
        let response = kip_ops(space, vec![op], false).await?;
        let rows = succeeded(&response, 0)
            .map_err(|error| {
                if position.kip.is_some() {
                    "invalid_cursor".into()
                } else {
                    error
                }
            })?
            .as_array()
            .cloned()
            .unwrap_or_default();
        let kip_next = response.results[0].next_cursor.clone();
        if position.skip > rows.len() {
            return Err("invalid_cursor".into());
        }
        // Resume after `index`: in the same query page, or at the next one.
        let after = |position: &EntityCursor, index: usize| {
            if index + 1 < rows.len() {
                Some(EntityCursor {
                    skip: index + 1,
                    ..position.clone()
                })
            } else {
                kip_next.clone().map(|kip| EntityCursor {
                    entity: position.entity.clone(),
                    kip: Some(kip),
                    skip: 0,
                })
            }
        };
        for (index, row) in rows.iter().enumerate().skip(position.skip) {
            if scanned == budget {
                result.scan_limited = true;
                result.next = Some(EntityCursor {
                    skip: index,
                    ..position.clone()
                });
                return Ok(result);
            }
            scanned += 1;
            let Some(id) = row.get(0).and_then(Value::as_str) else {
                result.hidden = true;
                continue;
            };
            // The incoming branch binds the subject; the outgoing leaves it null.
            let outgoing = row.get(1).is_none_or(Value::is_null);
            if filter.outgoing.is_some_and(|want| want != outgoing) {
                continue;
            }
            if !seen.insert((id.to_string(), outgoing)) {
                continue;
            }
            let Ok(native) = space.product_record(id).await else {
                result.hidden = true;
                continue;
            };
            if let Some(expected_state) = filter.state.as_deref() {
                let effective_state = if native.storage_state == "active" {
                    native.status.as_str()
                } else {
                    native.storage_state.as_str()
                };
                if effective_state != expected_state {
                    continue;
                }
            }
            let proposition_id = native.proposition_id.clone();
            let other_id = if outgoing {
                &native.object
            } else {
                &native.subject
            }
            .get("id")
            .and_then(Value::as_str)
            .map(str::to_string);
            let Some(mut record) = catalog::project(native, resolver, viewer).await? else {
                result.hidden = true;
                continue;
            };
            for source in &mut record.sources {
                if let Some(text) = &mut source.text
                    && let Some((offset, _)) = text.char_indices().nth(QUOTE_CHARS)
                {
                    text.truncate(offset);
                    source.text_truncated = true;
                }
            }
            let size = catalog::compact_display(&mut record)?;
            if bytes + size + 1 > RESPONSE_BUDGET {
                result.size_limited = true;
                result.next = Some(EntityCursor {
                    skip: index,
                    ..position.clone()
                });
                return Ok(result);
            }
            bytes += size + 1;
            result.claims.push(ScannedClaim {
                proposition_id,
                other_id,
                outgoing,
                record,
            });
            if result.claims.len() == limit {
                result.next = after(&position, index);
                return Ok(result);
            }
        }
        match kip_next {
            Some(kip) if scanned >= budget => {
                result.scan_limited = true;
                result.next = Some(EntityCursor {
                    entity: position.entity,
                    kip: Some(kip),
                    skip: 0,
                });
                return Ok(result);
            }
            Some(kip) => {
                position = EntityCursor {
                    entity: position.entity,
                    kip: Some(kip),
                    skip: 0,
                }
            }
            None => return Ok(result),
        }
    }
}

/// Belief status per Proposition. A failed projection leaves claims without
/// one rather than failing the page.
async fn beliefs(
    space: &Space,
    propositions: &[String],
) -> HashMap<String, (String, HashMap<String, String>)> {
    if propositions.is_empty() {
        return HashMap::new();
    }
    let operations: Vec<Operation> = propositions
        .iter()
        .map(|id| {
            kip_op(
                &BELIEF_AST,
                Map::from_iter([("id".into(), id.clone().into())]),
            )
        })
        .collect();
    let Ok(response) = kip_ops(space, operations, true).await else {
        return HashMap::new();
    };
    let mut beliefs = HashMap::new();
    for (index, id) in propositions.iter().enumerate() {
        let Ok(rows) = succeeded(&response, index) else {
            continue;
        };
        let Some(row) = rows.get(0) else { continue };
        let Some(status) = row.get(0).and_then(Value::as_str) else {
            continue;
        };
        let excluded = row
            .get(1)
            .and_then(Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .filter_map(|item| {
                        Some((
                            item.get("assertion_id")?.as_str()?.to_string(),
                            item.get("reason")?.as_str()?.to_string(),
                        ))
                    })
                    .collect()
            })
            .unwrap_or_default();
        beliefs.insert(id.clone(), (status.to_string(), excluded));
    }
    beliefs
}

/// Resolves the target entity header and `Viewer` in one batched KIP request.
async fn entity_and_viewer(
    space: &Space,
    id: Option<&str>,
    caller: Principal,
) -> Result<(Option<EntityView>, Viewer), BoxError> {
    let caller_key = caller.to_string();
    match id {
        None => {
            let response = kip_ops(
                space,
                vec![
                    kip_op(
                        &OWNER_AST,
                        Map::from_iter([("key".into(), caller_key.into())]),
                    ),
                    actor_op("$self"),
                    actor_op("$system"),
                ],
                true,
            )
            .await?;
            let entity = header_from_response(&response, 0, caller)?;
            let viewer = Viewer {
                owner: entity.as_ref().map(|e| e.id.clone()),
                brain: [
                    actor_id_from_response(&response, 1),
                    actor_id_from_response(&response, 2),
                ]
                .into_iter()
                .flatten()
                .collect(),
            };
            Ok((entity, viewer))
        }
        Some(id) => {
            let (header_op, actor_tag) = if let Some(actor) = brain_actor(id) {
                (
                    kip_op(&OWNER_AST, Map::from_iter([("key".into(), id.into())])),
                    Some(actor),
                )
            } else {
                if !id
                    .strip_prefix("C-")
                    .is_some_and(|seq| !seq.is_empty() && seq.bytes().all(|b| b.is_ascii_digit()))
                {
                    return Err("invalid_request".into());
                }
                (
                    kip_op(&CONCEPT_AST, Map::from_iter([("id".into(), id.into())])),
                    None,
                )
            };
            let response = kip_ops(
                space,
                vec![
                    header_op,
                    actor_op(&caller_key),
                    actor_op("$self"),
                    actor_op("$system"),
                ],
                true,
            )
            .await?;
            let entity = header_from_response(&response, 0, caller)?.map(|mut view| {
                if let Some(actor) = actor_tag {
                    view.actor = Some(actor.into());
                }
                view
            });
            let viewer = viewer_from_response(&response, 1);
            Ok((entity, viewer))
        }
    }
}

/// Who reads a claim: the caller's own Person Concept, and the Brain's own
/// actors (`$self`, `$system`), whose Concept may carry no key.
#[derive(Clone, Debug, Default)]
pub(crate) struct Viewer {
    pub owner: Option<String>,
    pub brain: Vec<String>,
}

/// Resolved in one request. A failed lookup leaves the record projection to
/// actor keys alone rather than failing the page.
pub(super) async fn viewer(space: &Space, caller: Principal) -> Viewer {
    let caller_key = caller.to_string();
    let Ok(response) = kip_ops(
        space,
        vec![
            actor_op(&caller_key),
            actor_op("$self"),
            actor_op("$system"),
        ],
        true,
    )
    .await
    else {
        return Viewer::default();
    };
    viewer_from_response(&response, 0)
}

fn actor_op(key: &str) -> Operation {
    kip_op(&ACTOR_AST, Map::from_iter([("key".into(), key.into())]))
}

fn actor_id_from_response(response: &Response, index: usize) -> Option<String> {
    succeeded(response, index)
        .ok()
        .and_then(|rows| rows.as_array()?.first()?.as_str().map(str::to_string))
}

fn viewer_from_response(response: &Response, start: usize) -> Viewer {
    Viewer {
        owner: actor_id_from_response(response, start),
        brain: [
            actor_id_from_response(response, start + 1),
            actor_id_from_response(response, start + 2),
        ]
        .into_iter()
        .flatten()
        .collect(),
    }
}

fn header_from_response(
    response: &Response,
    index: usize,
    caller: Principal,
) -> Result<Option<EntityView>, BoxError> {
    let row = succeeded(response, index)?
        .as_array()
        .and_then(|rows| rows.first())
        .cloned();
    Ok(row.and_then(|row| {
        view(
            &json!({"id":row.get(0)?,"name":row.get(1)?,"schema_ref":row.get(2)?,"key":row.get(3)}),
            caller,
        )
    }))
}

fn brain_actor(key: &str) -> Option<&'static str> {
    match key {
        "$self" => Some("self"),
        "$system" => Some("system"),
        _ => None,
    }
}

fn view(element: &Value, caller: Principal) -> Option<EntityView> {
    let id = element.get("id")?.as_str()?.to_string();
    let schema_ref = element.get("schema_ref")?.as_str()?;
    let type_name = schema_ref
        .rsplit('/')
        .next()
        .unwrap_or(schema_ref)
        .to_string();
    Some(EntityView {
        name: element
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or(&id)
            .to_string(),
        about_owner: type_name == "Person"
            && element.get("key").and_then(Value::as_str) == Some(&caller.to_string()),
        actor: element
            .get("key")
            .and_then(Value::as_str)
            .and_then(brain_actor)
            .map(str::to_string),
        type_name,
        id,
    })
}

fn kip_op(ast: &Command, parameters: Map<String, Value>) -> Operation {
    Operation {
        ast: Some(ast.clone()),
        parameters: Some(parameters),
        ..Default::default()
    }
}

async fn kip_ops(
    space: &Space,
    operations: Vec<Operation>,
    independent: bool,
) -> Result<Response, BoxError> {
    let request = Request {
        operations,
        execution: independent.then_some(Execution {
            mode: ExecutionMode::Independent,
            on_error: None,
            isolation: None,
            idempotency_key: None,
            extensions: None,
        }),
        ..Default::default()
    };
    space.execute_kip_readonly(request).await
}

fn succeeded(response: &Response, index: usize) -> Result<&Value, BoxError> {
    let result = response.results.get(index).ok_or("kip_failed")?;
    if !matches!(
        response.status,
        TopLevelStatus::Succeeded | TopLevelStatus::Partial
    ) || result.status != OperationStatus::Succeeded
    {
        return Err("kip_failed".into());
    }
    result.result.as_ref().ok_or_else(|| "kip_failed".into())
}
