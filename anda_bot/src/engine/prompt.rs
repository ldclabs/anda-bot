use std::collections::HashSet;

use anda_engine::extension::skill::SkillsReadTool;

use super::skill_library::SkillLibrary;

pub const KNOWN_PROMPT_COMMANDS: &[&str] = &[
    "new", "clear", "goal", "loop", "side", "btw", "steer", "skill", "stop", "cancel", "ping",
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PromptTokenKind {
    Command,
    Skill,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PromptTokenSpan {
    pub start: usize,
    pub end: usize,
    pub kind: PromptTokenKind,
    pub name: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum PromptCommand {
    #[default]
    Ping,
    // Ordinary text, including '/loop' (case-insensitive), which only has to
    // carry a prompt: interval and recurrence interpretation is left to the
    // model so localized time expressions can be handled naturally.
    Plain {
        prompt: String,
    },
    // '/goal', case-insensitive.
    // Intended for long-running tasks. When the main agent becomes idle after a turn,
    // a dedicated goal subagent evaluates whether the task is complete and can resume
    // the main agent via runner.follow_up when more work is needed.
    Goal {
        prompt: String,
    },
    // '/side' | '/btw', case-insensitive.
    // Runs the user's prompt in a separate subagent with a limited tool set, including
    // brain. It does not share context with the main agent and does not create a
    // conversation, so it is useful for handling temporary side requests without
    // interrupting the main agent's flow.
    Side {
        prompt: String,
    },
    // '/steer', case-insensitive.
    // Stops the next tool calls and uses a new prompt to redirect the model's
    // reasoning, typically to correct mistakes or adjust strategy instead of
    // continuing down the current path.
    Steer {
        prompt: String,
    },
    // '/skill', case-insensitive, followed by the skill name and prompt.
    // '$skill-name prompt' is a shorthand for the same behavior.
    // Routes the prompt through the named skill: a skill declaring
    // `execution: subagent` is delegated to its callable, and an inline one is
    // read with `skills_read` and followed in this conversation.
    Skill {
        skill: String,
        prompt: String,
    },
    // '/stop', case-insensitive, with an optional reason.
    // Stops the current in-flight task while keeping the conversation runner idle
    // and reusable for later input.
    Stop {
        reason: String,
    },
    // '/cancel', case-insensitive, with an optional reason.
    // Cancels the active conversation runner; the reason becomes the
    // failed_reason.
    Cancel {
        reason: String,
    },
    // '/new' | '/clear', case-insensitive.
    // Starts a new conversation, completing the current one if it exists, and
    // optionally uses the provided prompt as the new conversation's first message.
    New {
        prompt: Option<String>,
    },
    Invalid {
        reason: String,
    },
}

impl From<String> for PromptCommand {
    fn from(prompt: String) -> Self {
        let trimmed = prompt.trim();
        if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("/ping") {
            return Self::Ping;
        }

        if let Some(rest) = trimmed.strip_prefix('$') {
            return match split_skill(rest) {
                Some(skill) => Self::Skill {
                    skill: skill.to_string(),
                    prompt: trimmed.to_string(),
                },
                None => Self::Plain {
                    prompt: trimmed.to_string(),
                },
            };
        }

        let Some(stripped) = trimmed.strip_prefix('/') else {
            return Self::Plain { prompt };
        };
        let command_end = stripped.find(char::is_whitespace).unwrap_or(stripped.len());
        let command = stripped[..command_end].to_ascii_lowercase();
        let rest = stripped[command_end..].trim();
        let full = || trimmed.to_string();

        match command.as_str() {
            "goal" | "loop" | "side" | "btw" | "steer" if rest.is_empty() => Self::Invalid {
                reason: format!("/{command} requires a prompt"),
            },
            "goal" => Self::Goal { prompt: full() },
            "side" | "btw" => Self::Side { prompt: full() },
            "steer" => Self::Steer { prompt: full() },
            "skill" => match split_skill(rest) {
                Some(skill) => Self::Skill {
                    skill: skill.to_string(),
                    prompt: full(),
                },
                None => Self::Invalid {
                    reason: if rest.is_empty() {
                        "/skill requires a skill name"
                    } else {
                        "/skill requires a prompt after the skill name"
                    }
                    .to_string(),
                },
            },
            "stop" => Self::Stop {
                reason: rest.to_string(),
            },
            "cancel" => Self::Cancel {
                reason: rest.to_string(),
            },
            "new" | "clear" => Self::New {
                prompt: (!rest.is_empty()).then(full),
            },
            // '/loop' and unknown commands, such as a '/tmp/...' path.
            _ => Self::Plain { prompt: full() },
        }
    }
}

/// The skill name of `name prompt`, the text after `/skill` or `$`, when both
/// parts are present.
fn split_skill(input: &str) -> Option<&str> {
    let (skill, prompt) = input.split_once(char::is_whitespace)?;
    (!skill.is_empty() && !prompt.trim().is_empty()).then_some(skill)
}

/// Scans a user prompt for prompt command and inline `$skill-name` token spans.
///
/// - Leading `/command` is recognized only on the first non-whitespace token of
///   the prompt (against [`KNOWN_PROMPT_COMMANDS`] plus any `extra_commands`).
///   When the leading command is `/skill`, an immediately following skill name
///   on the same line is emitted as [`PromptTokenKind::Skill`].
/// - `$skill-name` is recognized anywhere outside fenced code blocks and inline
///   backtick code spans, provided it sits on valid token boundaries.
pub fn scan_prompt_tokens(text: &str, extra_commands: &[&str]) -> Vec<PromptTokenSpan> {
    let mut tokens = Vec::new();
    let mut scan_start = 0usize;

    if let Some((first_non_ws, first_ch)) = text.char_indices().find(|(_, ch)| !ch.is_whitespace())
        && first_ch == '/'
    {
        let after_slash = first_non_ws + 1;
        let cmd_len = text[after_slash..]
            .find(char::is_whitespace)
            .unwrap_or(text.len() - after_slash);
        let cmd_end = after_slash + cmd_len;
        let cmd_lower = text[after_slash..cmd_end].to_ascii_lowercase();
        let is_known = KNOWN_PROMPT_COMMANDS.contains(&cmd_lower.as_str())
            || extra_commands
                .iter()
                .any(|extra| extra.eq_ignore_ascii_case(&cmd_lower));
        if is_known {
            tokens.push(PromptTokenSpan {
                start: first_non_ws,
                end: cmd_end,
                kind: PromptTokenKind::Command,
                name: format!("/{cmd_lower}"),
            });
            scan_start = cmd_end;

            if cmd_lower == "skill" {
                let mut skill_start = cmd_end;
                while let Some(b' ' | b'\t') = text.as_bytes().get(skill_start) {
                    skill_start += 1;
                }
                if skill_start > cmd_end
                    && let Some(skill_end) = scan_skill_name_end(text, skill_start)
                {
                    tokens.push(PromptTokenSpan {
                        start: skill_start,
                        end: skill_end,
                        kind: PromptTokenKind::Skill,
                        name: text[skill_start..skill_end].to_string(),
                    });
                    scan_start = skill_end;
                }
            }
        }
    }

    scan_inline_dollar_skills(text, scan_start, &mut tokens);
    tokens
}

fn scan_skill_name_end(text: &str, start: usize) -> Option<usize> {
    let bytes = text.as_bytes();
    let first = *bytes.get(start)?;
    if !first.is_ascii_alphanumeric() {
        return None;
    }
    let mut end = start + 1;
    while let Some(&b) = bytes.get(end) {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_') {
            end += 1;
        } else {
            break;
        }
    }
    // Reject inline math `$x$` and member access `$obj.prop`, while still
    // allowing trailing sentence punctuation like `"Use $review-agent."`.
    let mut after = text[end..].chars();
    match after.next() {
        Some('$') => return None,
        Some('.') if after.next().is_some_and(|ch| ch.is_ascii_alphanumeric()) => return None,
        _ => {}
    }
    Some(end)
}

fn is_valid_dollar_prefix(text: &str, dollar_index: usize) -> bool {
    match text[..dollar_index].chars().next_back() {
        None => true,
        Some(ch) => !(ch.is_ascii_alphanumeric() || matches!(ch, '_' | '\\' | '$' | '/')),
    }
}

fn scan_inline_dollar_skills(text: &str, scan_start: usize, out: &mut Vec<PromptTokenSpan>) {
    let bytes = text.as_bytes();
    let len = bytes.len();
    let mut i = 0usize;
    let mut at_line_start = true;
    let mut fence: Option<(u8, usize)> = None;

    while i < len {
        if at_line_start {
            if let Some((next_i, next_fence)) = check_code_fence_line(text, i, fence) {
                fence = next_fence;
                i = next_i;
                at_line_start = true;
                continue;
            }
            if fence.is_some() {
                i = advance_to_next_line(bytes, i);
                at_line_start = true;
                continue;
            }
        }

        let b = bytes[i];
        if b == b'\n' {
            i += 1;
            at_line_start = true;
            continue;
        }
        at_line_start = false;

        if b == b'`' {
            let mut tick_len = 1;
            while i + tick_len < len && bytes[i + tick_len] == b'`' {
                tick_len += 1;
            }
            if let Some(close_end) = find_inline_code_close(bytes, i + tick_len, tick_len) {
                i = close_end;
                continue;
            }
            i += tick_len;
            continue;
        }

        if b == b'$'
            && i >= scan_start
            && is_valid_dollar_prefix(text, i)
            && let Some(end) = scan_skill_name_end(text, i + 1)
        {
            out.push(PromptTokenSpan {
                start: i,
                end,
                kind: PromptTokenKind::Skill,
                name: text[i + 1..end].to_string(),
            });
            i = end;
            continue;
        }

        let step = text[i..].chars().next().map_or(1, char::len_utf8);
        i += step;
    }
}

fn check_code_fence_line(
    text: &str,
    line_start: usize,
    active_fence: Option<(u8, usize)>,
) -> Option<(usize, Option<(u8, usize)>)> {
    let bytes = text.as_bytes();
    let len = bytes.len();
    let mut pos = line_start;
    let mut spaces = 0;
    while pos < len && bytes[pos] == b' ' && spaces < 3 {
        pos += 1;
        spaces += 1;
    }
    let ch = *bytes.get(pos)?;
    if ch != b'`' && ch != b'~' {
        return None;
    }
    let mut count = 0;
    while pos + count < len && bytes[pos + count] == ch {
        count += 1;
    }
    if count < 3 {
        return None;
    }
    let rest_start = pos + count;
    let line_end = bytes[rest_start..]
        .iter()
        .position(|&byte| byte == b'\n')
        .map_or(len, |rel| rest_start + rel);
    let rest = &bytes[rest_start..line_end];
    let next_line = if line_end < len { line_end + 1 } else { len };

    if let Some((fence_ch, fence_len)) = active_fence {
        if ch == fence_ch
            && count >= fence_len
            && rest
                .iter()
                .all(|&byte| matches!(byte, b' ' | b'\t' | b'\r'))
        {
            return Some((next_line, None));
        }
        return None;
    }

    // Backtick code fences cannot contain backticks in their info string.
    if ch == b'`' && rest.contains(&b'`') {
        return None;
    }
    Some((next_line, Some((ch, count))))
}

fn advance_to_next_line(bytes: &[u8], start: usize) -> usize {
    bytes[start..]
        .iter()
        .position(|&b| b == b'\n')
        .map_or(bytes.len(), |rel| start + rel + 1)
}

fn find_inline_code_close(bytes: &[u8], start: usize, tick_len: usize) -> Option<usize> {
    let len = bytes.len();
    let mut i = start;
    while i < len {
        // Stop at a blank line so an unclosed backtick cannot consume later paragraphs.
        if bytes[i] == b'\n' {
            let next = if i + 1 < len && bytes[i + 1] == b'\r' {
                i + 2
            } else {
                i + 1
            };
            if next < len && bytes[next] == b'\n' {
                return None;
            }
        }
        if bytes[i] == b'`' {
            let mut run = 1;
            while i + run < len && bytes[i + run] == b'`' {
                run += 1;
            }
            if run == tick_len {
                return Some(i + run);
            }
            i += run;
            continue;
        }
        i += 1;
    }
    None
}

/// Collects all distinct active skills referenced by a prompt, in first-seen
/// order, combining an explicit `/skill` command with any inline `$skill-name`
/// mentions outside code blocks.
pub fn extract_prompt_skills(
    primary_skill: Option<&str>,
    prompt: &str,
    skills: &SkillLibrary,
) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    let mut push_active = |name: &str| {
        if (skills.skill_subagent(name).is_some() || skills.has_active_skill(name))
            && seen.insert(name.to_string())
        {
            out.push(name.to_string());
        }
    };

    if let Some(skill) = primary_skill {
        push_active(skill);
    }
    for token in scan_prompt_tokens(prompt, &[]) {
        if token.kind == PromptTokenKind::Skill {
            push_active(&token.name);
        }
    }
    out
}

/// Builds the runtime instruction a `/skill` command turns into, plus the
/// callable name when the skill opted into subagent execution.
///
/// Only a skill declaring `execution: subagent` is dispatchable; the rest run
/// inline, which means the agent reads SKILL.md through `skills_read` and
/// follows it in this conversation, so the instruction has to say which.
/// `None` when no active skill has that name: the prompt then reaches the
/// model as typed, since `$HOME ...` names a variable far more often than a
/// skill.
pub fn skill_command_directive(
    skills: &SkillLibrary,
    skill: &str,
) -> Option<(Option<String>, String)> {
    if let Some(subagent) = skills.skill_subagent(skill) {
        let directive = format!(
            "Use the {} skill subagent to handle this request",
            subagent.name
        );
        return Some((Some(subagent.name), directive));
    }
    skills.has_active_skill(skill).then(|| {
        (
            None,
            format!(
                "Use the {skill} skill to handle this request: read it with {} and follow it in this conversation",
                SkillsReadTool::NAME
            ),
        )
    })
}

/// Builds combined subagent callables and runtime directives for one or more
/// active skills referenced in a prompt.
pub fn skill_commands_directives(
    skills: &SkillLibrary,
    skill_names: &[String],
) -> (Vec<String>, Option<String>) {
    let mut callables = Vec::new();
    let mut directives = Vec::new();
    for skill in skill_names {
        if let Some((callable, directive)) = skill_command_directive(skills, skill) {
            if let Some(callable) = callable
                && !callables.contains(&callable)
            {
                callables.push(callable);
            }
            directives.push(directive);
        }
    }
    let directive = (!directives.is_empty()).then(|| directives.join("\n"));
    (callables, directive)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prompt_command_parses_known_commands() {
        assert_eq!(PromptCommand::from("".to_string()), PromptCommand::Ping);
        assert_eq!(
            PromptCommand::from(" /GOAL ship the feature ".to_string()),
            PromptCommand::Goal {
                prompt: "/GOAL ship the feature".to_string()
            }
        );
        assert_eq!(
            PromptCommand::from("/btw what is my status?".to_string()),
            PromptCommand::Side {
                prompt: "/btw what is my status?".to_string()
            }
        );
        assert_eq!(
            PromptCommand::from("/skill frontend-design polish this".to_string()),
            PromptCommand::Skill {
                skill: "frontend-design".to_string(),
                prompt: "/skill frontend-design polish this".to_string()
            }
        );
        assert_eq!(
            PromptCommand::from("$frontend-design polish this".to_string()),
            PromptCommand::Skill {
                skill: "frontend-design".to_string(),
                prompt: "$frontend-design polish this".to_string()
            }
        );
        assert_eq!(
            PromptCommand::from("/stop because it is wrong".to_string()),
            PromptCommand::Stop {
                reason: "because it is wrong".to_string()
            }
        );
        assert_eq!(
            PromptCommand::from("/STOP".to_string()),
            PromptCommand::Stop {
                reason: String::new()
            }
        );
        assert_eq!(
            PromptCommand::from("/cancel because it is wrong".to_string()),
            PromptCommand::Cancel {
                reason: "because it is wrong".to_string()
            }
        );
        assert_eq!(
            PromptCommand::from("/new fresh start".to_string()),
            PromptCommand::New {
                prompt: Some("/new fresh start".to_string())
            }
        );
        assert_eq!(
            PromptCommand::from("/clear".to_string()),
            PromptCommand::New { prompt: None }
        );
    }

    #[test]
    fn prompt_command_keeps_loop_and_unknown_slash_text_plain() {
        for text in [
            "/loop 5m /side check status",
            "/loop 每5分钟 /side 检查状态",
            "/tmp/workspace path",
            "/unknown command",
        ] {
            assert_eq!(
                PromptCommand::from(text.to_string()),
                PromptCommand::Plain {
                    prompt: text.to_string()
                }
            );
        }
    }

    #[test]
    fn prompt_command_rejects_missing_required_arguments() {
        for command in ["/goal", "/loop", "/side", "/BTW", "/steer"] {
            assert_eq!(
                PromptCommand::from(command.to_string()),
                PromptCommand::Invalid {
                    reason: format!("{} requires a prompt", command.to_lowercase())
                }
            );
        }
        assert_eq!(
            PromptCommand::from("/skill".to_string()),
            PromptCommand::Invalid {
                reason: "/skill requires a skill name".to_string()
            }
        );
        assert_eq!(
            PromptCommand::from("/skill frontend-design".to_string()),
            PromptCommand::Invalid {
                reason: "/skill requires a prompt after the skill name".to_string()
            }
        );
        // A bare or name-only `$` is ordinary text.
        for text in ["$", "$frontend-design", "$ frontend-design polish"] {
            assert_eq!(
                PromptCommand::from(text.to_string()),
                PromptCommand::Plain {
                    prompt: text.to_string()
                }
            );
        }
    }

    #[test]
    fn prompt_command_parses_remaining_aliases() {
        assert!(matches!(
            PromptCommand::from("/ping".to_string()),
            PromptCommand::Ping
        ));
        assert!(matches!(
            PromptCommand::from("/side check the weather".to_string()),
            PromptCommand::Side { .. }
        ));
        assert!(matches!(
            PromptCommand::from("/steer focus on tests".to_string()),
            PromptCommand::Steer { .. }
        ));
    }

    #[tokio::test]
    async fn skill_directive_routes_only_active_skills() {
        let home = tempfile::tempdir().unwrap();
        let dir = home.path().join("skills").join("frontend-design");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("SKILL.md"),
            "---\nname: frontend-design\ndescription: Polish UI\n---\n\n# frontend-design\n",
        )
        .unwrap();
        let skills = SkillLibrary::for_test(home.path().to_path_buf());
        skills.reload().await.unwrap();

        let (callable, directive) = skill_command_directive(&skills, "frontend-design").unwrap();
        assert!(callable.is_none());
        assert!(directive.contains("read it with skills_read"));

        // `$HOME is unset` has the shape of a skill command but names no skill,
        // so it gets no directive and reaches the model as typed.
        assert_eq!(
            PromptCommand::from("$HOME is unset".to_string()),
            PromptCommand::Skill {
                skill: "HOME".to_string(),
                prompt: "$HOME is unset".to_string()
            }
        );
        assert!(skill_command_directive(&skills, "HOME").is_none());
    }

    #[test]
    fn scan_prompt_tokens_handles_leading_commands_and_mid_paragraph_skills() {
        let prompt = "/goal 请用 $review-agent 检查 diff，再用$git-assistant提交。";
        let tokens = scan_prompt_tokens(prompt, &[]);
        assert_eq!(tokens.len(), 3);
        assert_eq!(tokens[0].kind, PromptTokenKind::Command);
        assert_eq!(tokens[0].name, "/goal");
        assert_eq!(&prompt[tokens[0].start..tokens[0].end], "/goal");

        assert_eq!(tokens[1].kind, PromptTokenKind::Skill);
        assert_eq!(tokens[1].name, "review-agent");
        assert_eq!(&prompt[tokens[1].start..tokens[1].end], "$review-agent");

        assert_eq!(tokens[2].kind, PromptTokenKind::Skill);
        assert_eq!(tokens[2].name, "git-assistant");
        assert_eq!(&prompt[tokens[2].start..tokens[2].end], "$git-assistant");

        let skill_cmd = "/skill review-agent review this and run $git-assistant.";
        let tokens = scan_prompt_tokens(skill_cmd, &[]);
        assert_eq!(
            tokens
                .iter()
                .map(|t| (t.kind, t.name.as_str(), &skill_cmd[t.start..t.end]))
                .collect::<Vec<_>>(),
            vec![
                (PromptTokenKind::Command, "/skill", "/skill"),
                (PromptTokenKind::Skill, "review-agent", "review-agent"),
                (PromptTokenKind::Skill, "git-assistant", "$git-assistant"),
            ]
        );
    }

    #[test]
    fn scan_prompt_tokens_skips_code_math_escapes_and_identifiers() {
        let prompt = concat!(
            "Ignore `$code-skill` and ```sh\necho $fence-skill\n```\n",
            "Also ignore $x$, $$math$$, \\$escaped, foo$bar, /path/$seg, $obj.prop.\n",
            "Keep ($real-skill) and $second-skill,$third-skill!"
        );
        let tokens = scan_prompt_tokens(prompt, &[]);
        let names: Vec<_> = tokens.iter().map(|t| t.name.as_str()).collect();
        assert_eq!(names, vec!["real-skill", "second-skill", "third-skill"]);
    }

    #[test]
    fn scan_prompt_tokens_only_matches_commands_at_start_and_supports_extra_commands() {
        let mid_slash = "Please do not run /goal or /stop mid-sentence";
        assert!(scan_prompt_tokens(mid_slash, &[]).is_empty());

        let tui_cmd = "/memory status with $review-agent";
        let tokens = scan_prompt_tokens(tui_cmd, &["memory", "brain"]);
        assert_eq!(tokens.len(), 2);
        assert_eq!(tokens[0].kind, PromptTokenKind::Command);
        assert_eq!(tokens[0].name, "/memory");
        assert_eq!(tokens[1].kind, PromptTokenKind::Skill);
        assert_eq!(tokens[1].name, "review-agent");
    }

    #[tokio::test]
    async fn extract_prompt_skills_collects_multiple_active_skills_in_order() {
        let home = tempfile::tempdir().unwrap();
        for (name, desc, extra) in [
            ("review-agent", "Review diffs", ""),
            ("git-assistant", "Commit helper", "execution: subagent\n"),
        ] {
            let dir = home.path().join("skills").join(name);
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(
                dir.join("SKILL.md"),
                format!("---\nname: {name}\ndescription: {desc}\n{extra}---\n\n# {name}\n"),
            )
            .unwrap();
        }
        let skills = SkillLibrary::for_test(home.path().to_path_buf());
        skills.reload().await.unwrap();

        let prompt = concat!(
            "/goal 先用 $review-agent 审查，忽略 $HOME 和 `$git-assistant`，",
            "修复后再用 $git-assistant 提交（重复 $review-agent 只注入一次）。"
        );
        let extracted = extract_prompt_skills(None, prompt, &skills);
        assert_eq!(extracted, vec!["review-agent", "git-assistant"]);

        let (callables, directive) = skill_commands_directives(&skills, &extracted);
        assert_eq!(callables.len(), 1);
        let directive = directive.expect("combined directive");
        assert!(directive.contains("Use the review-agent skill"));
        assert!(directive.contains(&format!("Use the {} skill subagent", callables[0])));
    }
}
