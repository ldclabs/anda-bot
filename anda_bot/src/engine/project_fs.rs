//! Read-only file tools in the project directory a chat runs in.
//!
//! `anda_engine`'s workspace file tools reach only the roots they were built
//! with: request metadata may narrow those roots but never add one. So in a
//! CLI or desktop chat the shell ran in the project while these tools could
//! not see it. The project is granted out of band ([`CliWorkspaceGrants`]);
//! the wrapper resolves that grant per call, as the shell does, and derives
//! the tool with the project as its first root.
//!
//! The project is opened no wider than the shell would read it unasked: not
//! at all under request_approval, and on_risk refuses secret-like files. The
//! edit and write tools keep their own roots, since they have no approval
//! card and on_risk asks before the shell writes to a project.

use anda_core::{BoxError, FunctionDefinition, Resource, StateFeatures, Tool, ToolOutput};
use anda_engine::{
    context::BaseCtx,
    extension::fs::{ReadFileTool, SearchContentTool, SearchFileTool},
};
use std::path::{Path, PathBuf};

use super::{
    action::{ApprovalMode, approval_scope, live_request_meta, references_sensitive_path},
    shell_runtime::{CliWorkspaceGrants, call_workspace},
};
use crate::util::request_meta::keys;

pub(super) const READ_ONLY_TOOLS: [&str; 3] = [
    ReadFileTool::NAME,
    SearchFileTool::NAME,
    SearchContentTool::NAME,
];

/// A workspace file tool that can be rebuilt over other roots.
pub(crate) trait RootedFsTool: Tool<BaseCtx> + Sized {
    /// Appended to the description: what the tool does in a project chat.
    const PROJECT_NOTE: &'static str;

    /// Recursive content search cannot run the project's per-file approval check.
    const READS_MULTIPLE_FILES: bool = false;

    fn with_roots(roots: Vec<PathBuf>) -> Self;

    /// The tool as a Python script calls it, whose results no model reads.
    fn for_script(self) -> Self {
        self
    }

    /// The file whose content the call returns to the model, if any.
    fn read_path(_args: &Self::Args) -> Option<&str> {
        None
    }
}

impl RootedFsTool for ReadFileTool {
    const PROJECT_NOTE: &'static str = "In a chat opened on a project directory (anda CLI or Anda Desktop), it also reads that directory, ahead of these: relative paths resolve there first. Files there that look like secrets (.env, keys, tokens) may be refused; the shell can read them after asking the user. edit_file, write_file and apply_patch do not reach the project: change files there with the shell.";

    fn with_roots(roots: Vec<PathBuf>) -> Self {
        Self::with_workspaces(roots)
    }

    fn for_script(self) -> Self {
        // Its largest page: open() reads a file page by page.
        self.with_max_inline_bytes(256 * 1024)
    }

    fn read_path(args: &Self::Args) -> Option<&str> {
        Some(&args.path)
    }
}

impl RootedFsTool for SearchFileTool {
    const PROJECT_NOTE: &'static str = "In a chat opened on a project directory (anda CLI or Anda Desktop), it also searches that directory, ahead of these.";

    fn with_roots(roots: Vec<PathBuf>) -> Self {
        Self::with_workspaces(roots)
    }
}

impl RootedFsTool for SearchContentTool {
    const PROJECT_NOTE: &'static str = "A chat's additional project directory is searched only in full_access mode. Otherwise use search_file and read_file, or ask through the shell.";
    const READS_MULTIPLE_FILES: bool = true;

    fn with_roots(roots: Vec<PathBuf>) -> Self {
        Self::with_workspaces(roots)
    }
}

/// `T` over the configured roots, plus the chat's registered project.
pub(crate) struct ProjectFsTool<T> {
    tool: T,
    script_tool: T,
    roots: Vec<PathBuf>,
    grants: CliWorkspaceGrants,
    description: String,
}

impl<T: RootedFsTool> ProjectFsTool<T> {
    pub(crate) fn new(roots: Vec<PathBuf>, grants: CliWorkspaceGrants) -> Self {
        let tool = T::with_roots(roots.clone());
        let description = format!("{} {}", tool.description(), T::PROJECT_NOTE);
        Self {
            tool,
            script_tool: T::with_roots(roots.clone()).for_script(),
            roots,
            grants,
            description,
        }
    }
}

impl<T: RootedFsTool> Tool<BaseCtx> for ProjectFsTool<T> {
    type Args = T::Args;
    type Output = T::Output;

    crate::util::tool_effect::delegate_tool_core_methods!(tool);

    fn description(&self) -> String {
        self.description.clone()
    }

    fn definition(&self) -> FunctionDefinition {
        let mut definition = self.tool.definition();
        definition.description = self.description.clone();
        // Schemars includes serde defaults in these flat argument schemas.
        // Keep the runtime defaults and omit the keyword for strict decoders.
        if let Some(fields) = definition.parameters["properties"].as_object_mut() {
            for field in fields.values_mut() {
                if let Some(schema) = field.as_object_mut() {
                    schema.remove("default");
                }
            }
        }
        definition
    }

    async fn call(
        &self,
        ctx: BaseCtx,
        args: Self::Args,
        resources: Vec<Resource>,
    ) -> Result<ToolOutput<Self::Output>, BoxError> {
        let scope = approval_scope(&ctx);
        if T::READS_MULTIPLE_FILES && scope.external_user {
            return Err("External users cannot search workspace file contents".into());
        }
        #[cfg(feature = "code-mode")]
        let (in_script, read_for_append) = ctx
            .get_state::<super::code_mode::CallSite>()
            .filter(|site| site.is_direct(&ctx))
            .map_or((false, false), |site| (true, site.read_for_append));
        #[cfg(not(feature = "code-mode"))]
        let (in_script, read_for_append) = (false, false);
        let tool = if in_script {
            &self.script_tool
        } else {
            &self.tool
        };
        let Some(project) = call_workspace(Some(&self.grants), &ctx).await? else {
            return tool.call(ctx, args, resources).await;
        };
        match scope.mode {
            ApprovalMode::RequestApproval => {
                let name = tool.name();
                return tool.call(ctx, args, resources).await.map_err(|err| {
                    BoxError::from(format!(
                        "{err}. This chat asks before every tool call, so {name} does not open its project directory {}; read files there with the shell, which asks the user first",
                        project.display()
                    ))
                });
            }
            ApprovalMode::OnRisk | ApprovalMode::Custom => {
                if T::READS_MULTIPLE_FILES {
                    return tool.call(ctx, args, resources).await;
                }
                if let Some(path) = T::read_path(&args) {
                    refuse_secret(&project, path).await?;
                }
            }
            ApprovalMode::FullAccess => {}
        }
        // Append rewrites the file through write_file. Reading from the
        // project first could replace a different workspace file of the same name.
        if read_for_append {
            return tool.call(ctx, args, resources).await;
        }
        // An absolute path counts as inside a root only when it is spelled
        // under that root, so also root the project as the request names it
        // (through a symlink, say): the model sees and uses that spelling.
        let named = live_request_meta(&ctx).get_extra_as::<PathBuf>(keys::WORKSPACE);
        let roots = [Some(project), named]
            .into_iter()
            .flatten()
            .chain(self.roots.iter().cloned())
            .collect();
        let tool = T::with_roots(roots);
        let tool = if in_script { tool.for_script() } else { tool };
        tool.call(ctx, args, resources).await
    }
}

/// Refuses a secret-like file inside the project, which on_risk would ask
/// about before the shell read it. The check follows symlinks; a path that
/// does not resolve is left to the tool, which reports it or reads it from
/// another root.
async fn refuse_secret(project: &Path, path: &str) -> Result<(), BoxError> {
    let Ok(resolved) = tokio::fs::canonicalize(project.join(path)).await else {
        return Ok(());
    };
    let Ok(inside) = resolved.strip_prefix(project) else {
        return Ok(());
    };
    if references_sensitive_path(&inside.to_string_lossy()) {
        return Err(format!(
            "{path} in the project directory looks like a secret (.env, keys, tokens, credentials), and this chat asks before reading those. If the task needs it, read it with the shell, which asks the user first"
        )
        .into());
    }
    Ok(())
}

/// Whole-file read backing Python `open()` and `pathlib.Path` up to `max_bytes`
/// under the exact same workspace, project-grant, approval-mode, symlink,
/// hard-link, and secret-refusal rules as [`ProjectFsTool<ReadFileTool>`].
#[cfg(feature = "code-mode")]
pub(crate) async fn read_for_code_mode_open(
    configured_roots: &[PathBuf],
    grants: &CliWorkspaceGrants,
    ctx: &BaseCtx,
    requested_path: &str,
    for_append: bool,
    max_bytes: usize,
) -> Result<serde_json::Value, BoxError> {
    use base64::{Engine, engine::general_purpose::STANDARD as BASE64_STANDARD};
    use serde_json::json;

    if !crate::engine::MemoryPolicy::current(ctx).allows_tool(ReadFileTool::NAME) {
        return Err("This tool is disabled by the conversation's persistent memory policy.".into());
    }

    let trimmed = requested_path.trim();
    if trimmed.is_empty() {
        return Err("File path must not be empty".into());
    }

    let scope = approval_scope(ctx);
    let project = call_workspace(Some(grants), ctx).await?;
    let mut reject_note: Option<String> = None;

    let mut roots: Vec<PathBuf> = Vec::new();
    if let Some(project_dir) = &project {
        match scope.mode {
            ApprovalMode::RequestApproval => {
                reject_note = Some(format!(
                    "This chat asks before every tool call, so read_file does not open its project directory {}; read files there with the shell, which asks the user first",
                    project_dir.display()
                ));
            }
            ApprovalMode::OnRisk | ApprovalMode::Custom => {
                refuse_secret(project_dir, trimmed).await?;
                if !for_append {
                    roots.push(project_dir.clone());
                    if let Some(named) =
                        live_request_meta(ctx).get_extra_as::<PathBuf>(keys::WORKSPACE)
                    {
                        roots.push(named);
                    }
                }
            }
            ApprovalMode::FullAccess => {
                if !for_append {
                    roots.push(project_dir.clone());
                    if let Some(named) =
                        live_request_meta(ctx).get_extra_as::<PathBuf>(keys::WORKSPACE)
                    {
                        roots.push(named);
                    }
                }
            }
        }
    }

    let mut canon_configured = Vec::with_capacity(configured_roots.len());
    for root in configured_roots {
        if let Ok(canon) = tokio::fs::canonicalize(root).await {
            canon_configured.push((root.clone(), canon));
        }
    }

    // Prioritize an untrusted request narrowing hint only when it stays inside a configured root.
    if let Some(narrowed) = ctx.meta().get_extra_as::<PathBuf>(keys::WORKSPACE)
        && let Ok(canon_narrowed) = tokio::fs::canonicalize(&narrowed).await
        && canon_configured
            .iter()
            .any(|(_, canon_root)| canon_narrowed.starts_with(canon_root))
    {
        roots.push(narrowed);
    }
    roots.extend(configured_roots.iter().cloned());

    let req_path = Path::new(trimmed);
    let mut resolved_file: Option<PathBuf> = None;
    let mut escape_err: Option<String> = None;

    for root in &roots {
        let Ok(canon_root) = tokio::fs::canonicalize(root).await else {
            continue;
        };
        let candidate = if req_path.is_absolute() {
            if !req_path.starts_with(root) && !req_path.starts_with(&canon_root) {
                continue;
            }
            req_path.to_path_buf()
        } else {
            root.join(req_path)
        };
        match tokio::fs::canonicalize(&candidate).await {
            Ok(canon_target) => {
                if canon_target.starts_with(&canon_root) {
                    resolved_file = Some(canon_target);
                    break;
                }
                escape_err = Some(format!(
                    "Access denied: {trimmed} resolves outside workspace {}",
                    canon_root.display()
                ));
            }
            Err(_) => continue,
        }
    }

    let Some(target) = resolved_file else {
        if let Some(err) = escape_err {
            return Err(err.into());
        }
        let ws_list = roots
            .iter()
            .map(|p| p.display().to_string())
            .collect::<Vec<_>>()
            .join(", ");
        let base_msg = format!("File not found: {trimmed} (workspaces: {ws_list})");
        return Err(match reject_note {
            Some(note) => format!("{base_msg}. {note}").into(),
            None => base_msg.into(),
        });
    };

    let meta = tokio::fs::metadata(&target).await?;
    if !meta.is_file() {
        return Err(format!("{trimmed} is not a regular file").into());
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if meta.nlink() > 1 {
            return Err("Access to multiply-linked files is not allowed".into());
        }
    }
    if meta.len() > max_bytes as u64 {
        return Err(format!(
            "{trimmed} ({} bytes) exceeds the {} MiB open() limit; use tools.read_file with start_line and limit, or use the shell tool",
            meta.len(),
            max_bytes / (1024 * 1024)
        )
        .into());
    }

    let data = tokio::fs::read(&target).await?;
    if data.len() > max_bytes {
        return Err(format!(
            "{trimmed} ({} bytes) exceeds the {} MiB open() limit; use tools.read_file with start_line and limit, or use the shell tool",
            data.len(),
            max_bytes / (1024 * 1024)
        )
        .into());
    }

    if !data.contains(&0) {
        match String::from_utf8(data) {
            Ok(utf8_text) => return Ok(json!({"raw_utf8": utf8_text})),
            Err(err) => {
                let bytes = err.into_bytes();
                let raw_b64 = BASE64_STANDARD.encode(&bytes);
                if let Some(enc) = anda_core::platform_text_encoding()
                    && let Some(decoded) =
                        anda_core::text_from_bytes_with_encoding(&bytes, Some(enc))
                {
                    return Ok(json!({
                        "raw_b64": raw_b64,
                        "encoding": anda_core::text_encoding_label(enc),
                        "text": decoded,
                    }));
                }
                return Ok(json!({"raw_b64": raw_b64, "encoding": "base64"}));
            }
        }
    }

    Ok(json!({
        "raw_b64": BASE64_STANDARD.encode(&data),
        "encoding": "base64",
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::agent::SessionRequestMeta;
    use anda_core::{Principal, RequestMeta};
    use anda_engine::extension::fs::{ReadFileArgs, SearchContentArgs, SearchFileArgs};
    use serde_json::json;

    struct Dirs {
        _temp: tempfile::TempDir,
        default: PathBuf,
        project: PathBuf,
    }

    /// A configured root holding `notes.md`, and a project outside it holding
    /// `CHANGELOG.md` and `.env`.
    async fn dirs() -> Dirs {
        let temp = tempfile::tempdir().unwrap();
        let default = temp.path().join("default");
        let project = temp.path().join("project");
        tokio::fs::create_dir_all(&default).await.unwrap();
        tokio::fs::create_dir_all(&project).await.unwrap();
        tokio::fs::write(default.join("notes.md"), "notes")
            .await
            .unwrap();
        tokio::fs::write(project.join("CHANGELOG.md"), "# Changelog")
            .await
            .unwrap();
        tokio::fs::write(project.join(".env"), "API_KEY=1")
            .await
            .unwrap();
        Dirs {
            _temp: temp,
            default,
            project,
        }
    }

    fn request_ctx(
        caller: Principal,
        source: String,
        workspace: &Path,
        mode: Option<&str>,
    ) -> BaseCtx {
        let mut meta = RequestMeta::default();
        meta.extra.insert(keys::SOURCE.to_string(), json!(source));
        meta.extra.insert(
            keys::WORKSPACE.to_string(),
            json!(workspace.to_string_lossy()),
        );
        if let Some(mode) = mode {
            meta.extra
                .insert(keys::APPROVAL_MODE.to_string(), json!(mode));
        }
        let ctx = anda_engine::engine::EngineBuilder::new()
            .mock_ctx()
            .base
            .with_caller(caller);
        ctx.set_state(SessionRequestMeta::new(meta));
        ctx
    }

    fn cli_ctx(caller: Principal, project: &Path, mode: Option<&str>) -> BaseCtx {
        request_ctx(caller, format!("cli:{}", project.display()), project, mode)
    }

    async fn read(
        tool: &ProjectFsTool<ReadFileTool>,
        ctx: &BaseCtx,
        path: &str,
    ) -> Result<String, BoxError> {
        let args = ReadFileArgs {
            path: path.to_string(),
            ..Default::default()
        };
        Ok(tool
            .call(ctx.clone(), args, Vec::new())
            .await?
            .output
            .content)
    }

    #[tokio::test]
    async fn read_file_reaches_only_a_registered_project() {
        let dirs = dirs().await;
        let owner = Principal::management_canister();
        let grants = CliWorkspaceGrants::new(owner);
        let tool = ProjectFsTool::<ReadFileTool>::new(vec![dirs.default.clone()], grants.clone());
        crate::util::json_schema::assert_openai_strict_parameters(&tool.definition().parameters);
        let ctx = cli_ctx(owner, &dirs.project, None);

        let err = read(&tool, &ctx, "CHANGELOG.md").await.unwrap_err();
        assert!(err.to_string().contains("not registered"), "{err}");

        grants.register(&dirs.project).await.unwrap();
        assert_eq!(
            read(&tool, &ctx, "CHANGELOG.md").await.unwrap(),
            "# Changelog"
        );
        let absolute = dirs.project.join("CHANGELOG.md");
        assert_eq!(
            read(&tool, &ctx, &absolute.to_string_lossy())
                .await
                .unwrap(),
            "# Changelog"
        );
        // The configured roots stay reachable behind the project.
        assert_eq!(read(&tool, &ctx, "notes.md").await.unwrap(), "notes");

        // Another caller cannot use the owner's registration.
        let stranger = cli_ctx(Principal::anonymous(), &dirs.project, None);
        let err = read(&tool, &stranger, "CHANGELOG.md").await.unwrap_err();
        assert!(err.to_string().contains("only the local owner"), "{err}");

        // Other sources keep the configured roots, whatever workspace they name.
        let im = request_ctx(owner, "telegram".to_string(), &dirs.project, None);
        assert!(read(&tool, &im, "CHANGELOG.md").await.is_err());
        assert_eq!(read(&tool, &im, "notes.md").await.unwrap(), "notes");
    }

    #[tokio::test]
    async fn project_reads_follow_the_approval_mode() {
        let dirs = dirs().await;
        let owner = Principal::management_canister();
        let grants = CliWorkspaceGrants::new(owner);
        grants.register(&dirs.project).await.unwrap();
        let tool = ProjectFsTool::<ReadFileTool>::new(vec![dirs.default.clone()], grants);

        let on_risk = cli_ctx(owner, &dirs.project, None);
        for path in [".env".into(), dirs.project.join(".env").to_string_lossy()] {
            let err = read(&tool, &on_risk, &path).await.unwrap_err();
            assert!(err.to_string().contains("looks like a secret"), "{err}");
        }
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(dirs.project.join(".env"), dirs.project.join("config"))
                .unwrap();
            let err = read(&tool, &on_risk, "config").await.unwrap_err();
            assert!(err.to_string().contains("looks like a secret"), "{err}");
        }

        let full_access = cli_ctx(owner, &dirs.project, Some("full_access"));
        assert_eq!(
            read(&tool, &full_access, ".env").await.unwrap(),
            "API_KEY=1"
        );

        let ask_always = cli_ctx(owner, &dirs.project, Some("request_approval"));
        let err = read(&tool, &ask_always, "CHANGELOG.md").await.unwrap_err();
        assert!(
            err.to_string().contains("asks before every tool call"),
            "{err}"
        );
        assert_eq!(read(&tool, &ask_always, "notes.md").await.unwrap(), "notes");
    }

    #[tokio::test]
    async fn search_file_lists_the_project_first() {
        let dirs = dirs().await;
        let owner = Principal::management_canister();
        let grants = CliWorkspaceGrants::new(owner);
        grants.register(&dirs.project).await.unwrap();
        let tool = ProjectFsTool::<SearchFileTool>::new(vec![dirs.default.clone()], grants);
        crate::util::json_schema::assert_openai_strict_parameters(&tool.definition().parameters);
        assert!(tool.description().ends_with(SearchFileTool::PROJECT_NOTE));
        assert_eq!(
            tool.definition().description,
            tool.description(),
            "the model sees the note"
        );

        let args = SearchFileArgs {
            pattern: "*.md".to_string(),
            ..Default::default()
        };
        let found = tool
            .call(cli_ctx(owner, &dirs.project, None), args, Vec::new())
            .await
            .unwrap()
            .output
            .paths;
        assert_eq!(found, vec!["CHANGELOG.md", "notes.md"]);
    }

    #[tokio::test]
    async fn content_search_respects_project_grants_and_approval() {
        let dirs = dirs().await;
        let owner = Principal::management_canister();
        let grants = CliWorkspaceGrants::new(owner);
        let tool =
            ProjectFsTool::<SearchContentTool>::new(vec![dirs.default.clone()], grants.clone());
        crate::util::json_schema::assert_openai_strict_parameters(&tool.definition().parameters);
        let args = SearchContentArgs {
            pattern: "Changelog|notes|API_KEY".into(),
            include_ignored: true,
            ..Default::default()
        };
        let full = cli_ctx(owner, &dirs.project, Some("full_access"));
        assert!(tool.call(full.clone(), args.clone(), vec![]).await.is_err());
        grants.register(&dirs.project).await.unwrap();
        for mode in [None, Some("custom"), Some("request_approval")] {
            let ctx = cli_ctx(owner, &dirs.project, mode);
            let result = tool.call(ctx, args.clone(), vec![]).await.unwrap();
            assert_eq!(result.output.matches.len(), 1);
            assert_eq!(result.output.matches[0].path, "notes.md");
            assert!(!result.model_output.unwrap().text.contains("API_KEY"));
        }
        let result = tool.call(full, args.clone(), vec![]).await.unwrap();
        assert_eq!(result.output.files_matched, 3);

        let external = anda_engine::engine::EngineBuilder::new().mock_ctx().base;
        let mut meta = RequestMeta::default();
        meta.extra.insert(keys::EXTERNAL_USER.into(), json!(true));
        external.set_state(SessionRequestMeta::new(meta));
        assert!(tool.call(external, args, vec![]).await.is_err());
    }
}
