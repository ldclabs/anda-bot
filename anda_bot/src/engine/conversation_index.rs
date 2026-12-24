//! Opens the conversation collections with an index that skips the work in
//! progress.
//!
//! A running session saves its conversation after every step, and a full-text
//! index re-tokenizes the whole document whenever its text changes. A long turn
//! would index everything said so far again and again, so the tool calls and
//! outputs at the end of a conversation are indexed once, with the message that
//! follows them: the agent's answer, or the next one from the user.

use anda_core::BoxError;
use anda_db::{
    collection::CollectionConfig,
    database::AndaDB,
    error::DBError,
    index::{BM25, DefaultIndexHooks, IndexHooks, jieba_tokenizer, virtual_searchable_text},
    schema::{Document, Fv},
};
use anda_engine::memory::{Conversation, Conversations};
use std::{borrow::Cow, sync::Arc};

struct ConversationIndexHooks;

impl IndexHooks for ConversationIndexHooks {
    fn bm25_index_value<'a>(&self, index: &BM25, doc: &'a Document) -> Option<Cow<'a, str>> {
        let Some(Fv::Array(messages)) = doc.get_field("messages") else {
            return DefaultIndexHooks.bm25_index_value(index, doc);
        };
        let settled = messages
            .iter()
            .rposition(|message| !is_tool_step(message))
            .map_or(0, |last| last + 1);
        let mut values: Vec<_> = messages[..settled].iter().map(Some).collect();
        for name in index
            .virtual_field()
            .iter()
            .filter(|name| *name != "messages")
        {
            values.push(doc.get_field(name));
        }
        virtual_searchable_text(&values)
    }
}

/// Whether the turn goes on after this message. The index follows changes of
/// its own fields only, so this cannot ask for the conversation's status.
fn is_tool_step(message: &Fv) -> bool {
    let Fv::Json(message) = message else {
        return false;
    };
    message["role"] == "tool"
        || message["content"]
            .as_array()
            .is_some_and(|parts| parts.iter().any(|part| part["type"] == "ToolCall"))
}

/// Opens or creates the named conversations collection.
///
/// `Conversations::connect` takes no hooks but adopts a collection that is
/// already open, so this opens it first, set up as the engine does. A test
/// compares the two after an engine upgrade.
pub(crate) async fn connect_conversations(
    db: Arc<AndaDB>,
    name: String,
) -> Result<Conversations, BoxError> {
    let mut schema = Conversation::schema()?;
    schema.with_version(4);
    db.open_or_create_collection(
        schema,
        CollectionConfig {
            name: name.clone(),
            description: "conversations collection".to_string(),
        },
        async |collection| {
            collection.set_tokenizer(jieba_tokenizer());
            collection.set_index_hooks(Arc::new(ConversationIndexHooks));
            collection.create_btree_index_nx(&["user"]).await?;
            collection.create_btree_index_nx(&["thread"]).await?;
            collection.create_btree_index_nx(&["period"]).await?;
            collection
                .create_bm25_index_nx(&["messages", "resources", "artifacts"])
                .await?;
            Ok::<(), DBError>(())
        },
    )
    .await?;
    Conversations::connect(db, name).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use anda_core::{Json, Principal};
    use anda_engine::memory::ConversationRef;
    use serde_json::json;

    fn message(role: &str, text: &str) -> Json {
        json!({"role": role, "content": [{"type": "Text", "text": text}]})
    }

    fn tool_step(text: &str) -> [Json; 2] {
        [
            json!({"role": "assistant", "content": [
                {"type": "Text", "text": "looking"},
                {"type": "ToolCall", "name": "shell", "args": {"command": "ls"}, "callId": "c"}
            ]}),
            json!({"role": "tool", "content": [
                {"type": "ToolOutput", "name": "shell", "output": text, "callId": "c"}
            ]}),
        ]
    }

    #[tokio::test]
    async fn the_collection_is_set_up_as_the_engine_does() {
        let db = crate::test_support::memory_db("conversation_index_setup").await;
        connect_conversations(db.clone(), "bot".into())
            .await
            .unwrap();
        Conversations::connect(db.clone(), "engine".into())
            .await
            .unwrap();
        let mut setups = Vec::new();
        for name in ["bot", "engine"] {
            let collection = db
                .open_collection(name.to_string(), async |_| Ok(()))
                .await
                .unwrap();
            let metadata = collection.metadata();
            setups.push((
                metadata.schema,
                metadata.btree_indexes,
                metadata.bm25_indexes,
                metadata.hnsw_indexes,
                metadata.config.description,
                collection.tokenize("long-term memory 长期记忆"),
            ));
        }
        assert_eq!(
            format!("{:?}", setups[0]),
            format!("{:?}", setups[1]),
            "connect_conversations must follow Conversations::connect"
        );
    }

    #[tokio::test]
    async fn tool_steps_are_searchable_once_the_agent_answers() {
        let db = crate::test_support::memory_db("conversation_index").await;
        let conversations = connect_conversations(db, "bot".into()).await.unwrap();
        let user = Principal::management_canister();
        let found = async |query: &str| {
            conversations
                .search_conversations(&user, query.to_string(), Some(10))
                .await
                .unwrap()
                .len()
        };
        let mut conversation = Conversation {
            user,
            messages: vec![message("user", "compare the orchards")],
            ..Default::default()
        };
        conversation._id = conversations
            .add_conversation(ConversationRef::from(&conversation))
            .await
            .unwrap();
        let save = async |conversation: &Conversation| {
            conversations
                .update_conversation(conversation._id, conversation.to_changes().unwrap())
                .await
                .unwrap()
        };
        for word in ["apricot", "quince"] {
            conversation.messages.extend(tool_step(word));
            save(&conversation).await;
            assert_eq!(found(word).await, 0, "{word} is still being worked on");
            assert_eq!(found("orchards").await, 1);
        }
        conversation
            .messages
            .push(message("assistant", "pears win"));
        save(&conversation).await;
        for word in ["orchards", "apricot", "quince", "pears"] {
            assert_eq!(found(word).await, 1, "{word}");
        }

        // The next turn keeps what earlier turns said searchable.
        conversation
            .messages
            .push(message("user", "now the vineyards"));
        conversation.messages.extend(tool_step("muscat"));
        save(&conversation).await;
        for (word, expected) in [("apricot", 1), ("vineyards", 1), ("muscat", 0)] {
            assert_eq!(found(word).await, expected, "{word}");
        }
        // A stopped turn is indexed with the message that follows it.
        conversation.messages.push(message("user", "stopped"));
        save(&conversation).await;
        assert_eq!(found("muscat").await, 1);
        conversations
            .delete_conversation(conversation._id)
            .await
            .unwrap();
        assert_eq!(found("orchards").await, 0);
    }
}
