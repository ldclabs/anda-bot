//! Shared AndaDB collection helpers for concurrently modified document stores
//! (`CronStore`, `TriggerStore`, etc.).

use anda_core::BoxError;
use anda_db::{
    collection::Collection,
    error::DBError,
    index::BTree,
    query::{Filter, RangeQuery},
    schema::Fv,
};
use serde::{Serialize, de::DeserializeOwned};
use serde_json::Value;
use std::collections::BTreeMap;

/// Reads a document that may have been removed concurrently.
pub(crate) async fn get_existing<T: DeserializeOwned>(
    collection: &Collection,
    id: u64,
) -> Result<Option<T>, BoxError> {
    match collection.get_as(id).await {
        Ok(doc) => Ok(Some(doc)),
        Err(DBError::NotFound { .. }) => Ok(None),
        Err(err) => Err(err.into()),
    }
}

/// Every field of `doc` except `_id`, typed by `collection`'s schema.
pub(crate) fn patch_of<T: Serialize>(
    collection: &Collection,
    doc: &T,
) -> Result<BTreeMap<String, Fv>, BoxError> {
    let schema = collection.schema();
    let Value::Object(fields) = serde_json::to_value(doc)? else {
        return Err("document must serialize to an object".into());
    };
    let mut patch = BTreeMap::new();
    for (name, value) in fields {
        if name == "_id" {
            continue;
        }
        let field_type = schema.get_field(&name).map(|field| field.r#type());
        patch.insert(name, Fv::serialized(&value, field_type)?);
    }
    Ok(patch)
}

/// Updates only the fields that changed between `before` and `after`.
pub(crate) async fn update_changed<T: Serialize>(
    collection: &Collection,
    id: u64,
    before: &T,
    after: &T,
) -> Result<bool, BoxError> {
    let previous = patch_of(collection, before)?;
    let mut patch = patch_of(collection, after)?;
    patch.retain(|key, value| previous.get(key) != Some(value));
    if patch.is_empty() {
        return Ok(false);
    }
    collection.update(id, patch).await?;
    Ok(true)
}

/// Newest-first cursor page of `scope` matches, returned in ascending id order.
pub(crate) async fn newest_page<T: DeserializeOwned>(
    collection: &Collection,
    scope: Option<Filter>,
    cursor: Option<String>,
    limit: Option<usize>,
) -> Result<(Vec<T>, Option<String>), BoxError> {
    let limit = limit.unwrap_or(10).clamp(1, 100);
    let cursor = match BTree::from_cursor::<u64>(&cursor)? {
        Some(cursor) => cursor,
        None => collection.max_document_id() + 1,
    };
    let below = Filter::Field(("_id".to_string(), RangeQuery::Lt(Fv::U64(cursor))));
    let filter = match scope {
        Some(scope) => Filter::And(vec![Box::new(scope), Box::new(below)]),
        None => below,
    };
    let ids = collection.query_last_ids(filter, Some(limit)).await?;
    let next_cursor = if ids.len() >= limit {
        ids.first().and_then(BTree::to_cursor)
    } else {
        None
    };
    let mut rows = Vec::with_capacity(ids.len());
    for id in ids {
        rows.extend(get_existing(collection, id).await?);
    }
    Ok((rows, next_cursor))
}

/// Latest `limit` documents matching `filter`, ordered newest first.
pub(crate) async fn recent_docs<T: DeserializeOwned>(
    collection: &Collection,
    filter: Filter,
    limit: usize,
) -> Result<Vec<T>, BoxError> {
    let ids = collection.query_last_ids(filter, Some(limit)).await?;
    let mut rows = Vec::with_capacity(ids.len());
    for id in ids.into_iter().rev() {
        rows.extend(get_existing(collection, id).await?);
    }
    Ok(rows)
}
