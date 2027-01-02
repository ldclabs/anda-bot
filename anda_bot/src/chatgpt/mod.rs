pub mod api;
pub mod setup;
#[cfg(test)]
mod tests;

pub use anda_chatgpt::*;

pub async fn completion_models(
    service: &std::sync::Arc<ChatGptService>,
    providers: &[crate::config::ModelProvider],
) -> Vec<(String, anda_engine::model::Model)> {
    let specs: Vec<model::ChatGptModelSpec> = providers
        .iter()
        .filter_map(|p| {
            let crate::config::ModelAuth::Chatgpt { profile } = &p.auth else {
                return None;
            };
            Some(model::ChatGptModelSpec {
                profile: profile.clone(),
                slug: p.model.clone(),
                selection_id: p.selection_id(),
                effort: p.effort,
                context_window: p.context_window,
                labels: p.labels.clone(),
                disabled: p.disabled,
            })
        })
        .collect();
    model::completion_models(service, &specs).await
}
