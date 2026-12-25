use anda_core::BoxError;
use clap::{Subcommand, ValueEnum};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

#[derive(Debug, Clone, Copy, ValueEnum, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum EvaluationTrack {
    Memory,
    Agent,
}

#[derive(Subcommand)]
pub enum EvaluationCommand {
    /// Freeze a synthetic comparison plan without calling any model (requires mib).
    Plan {
        #[arg(long)]
        model_config: PathBuf,
        #[arg(long, default_value = "MIB_MODEL_API_KEY")]
        api_key_env: String,
        #[arg(long, value_enum, default_value = "memory")]
        track: EvaluationTrack,
        #[arg(long, default_value_t = 1)]
        repeats: u32,
        #[arg(long, default_value_t = 180)]
        operation_seconds: u64,
        #[arg(long, default_value_t = 1800)]
        evaluation_seconds: u64,
        /// Case ids to run, comma separated; every frozen case when omitted.
        #[arg(long, value_delimiter = ',')]
        cases: Vec<String>,
        /// Cumulative planner-input budget of one Recall, 1..=131072. A budget
        /// below one planning request makes Recall answer from its fixed reads.
        #[arg(long, default_value_t = 32768, value_parser = clap::value_parser!(u32).range(1..=131_072))]
        recall_context_tokens: u32,
        #[arg(long)]
        output: PathBuf,
    },
    /// Explicitly run a frozen plan; model calls may incur costs (requires mib).
    Run {
        #[arg(long)]
        plan: PathBuf,
        #[arg(long)]
        output: PathBuf,
    },
    /// Rebuild a report from recorded results without invoking a model (requires mib).
    Report { directory: PathBuf },
}

pub async fn run(command: &EvaluationCommand) -> Result<(), BoxError> {
    #[cfg(feature = "mib")]
    {
        let converted = match command {
            EvaluationCommand::Plan {
                model_config,
                api_key_env,
                track,
                repeats,
                operation_seconds,
                evaluation_seconds,
                cases,
                recall_context_tokens,
                output,
            } => anda_mib::evaluator::EvaluationCommand::Plan {
                model_config: model_config.clone(),
                api_key_env: api_key_env.clone(),
                track: match track {
                    EvaluationTrack::Memory => anda_mib::evaluator::EvaluationTrack::Memory,
                    EvaluationTrack::Agent => anda_mib::evaluator::EvaluationTrack::Agent,
                },
                repeats: *repeats,
                operation_seconds: *operation_seconds,
                evaluation_seconds: *evaluation_seconds,
                cases: cases.clone(),
                recall_context_tokens: *recall_context_tokens,
                output: output.clone(),
            },
            EvaluationCommand::Run { plan, output } => {
                anda_mib::evaluator::EvaluationCommand::Run {
                    plan: plan.clone(),
                    output: output.clone(),
                }
            }
            EvaluationCommand::Report { directory } => {
                anda_mib::evaluator::EvaluationCommand::Report {
                    directory: directory.clone(),
                }
            }
        };
        Box::pin(anda_mib::evaluator::run(&converted, crate::mib_host_deps())).await
    }
    #[cfg(not(feature = "mib"))]
    {
        let _ = command;
        Err("This build does not include memory evaluation. Build with --features mib; everyday memory does not require it. / 此构建不含评测组件，日常记忆无需启用它。".into())
    }
}
