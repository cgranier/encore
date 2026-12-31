//! Coding agents launched from a command line: how to reopen one without
//! running its initial prompt a second time.
//!
//! `omarchy-agent-prompt` and `encore agent` start an agent with a one-off
//! prompt in its argv (`cursor-agent --yolo --trust agent -- "…"`). A
//! terminal keeps that argv for as long as the window lives, so replaying it
//! on restore would run the prompt again on every boot. Everything here is
//! pure: it drops the prompt and, when the live conversation is known, points
//! the command at that conversation.

use crate::terminal::unwrap_program_name;

/// How an agent is told to reopen a known conversation.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Resume {
    /// `--resume <id>` after the other options.
    Flag,
    /// `codex resume <id>` before the other options.
    Codex,
    /// Encore does not look up this agent's conversations.
    None,
}

/// What a bare argument means.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Bare {
    /// The initial prompt.
    Prompt,
    /// The initial prompt only after `--`; other arguments are left alone.
    AfterDashes,
    /// Something else, such as a project directory.
    Keep,
    /// A project directory, unless it reads like a sentence.
    Directory,
}

/// Command-line grammar of one agent. Every list is space-separated.
#[derive(Clone, Copy)]
struct Spec {
    name: &'static str,
    resume: Resume,
    bare: Bare,
    /// Kept options without a value.
    switch: &'static str,
    /// Kept options with one value.
    value: &'static str,
    /// Kept options with one or more values.
    values: &'static str,
    /// Kept options with an optional value.
    maybe: &'static str,
    /// One-off options without a value (headless mode), always dropped.
    once: &'static str,
    /// Options carrying the initial prompt, always dropped with their value.
    prompt: &'static str,
    /// Prompt attachments taking one or more values, always dropped.
    prompts: &'static str,
    /// Prompt options with an optional value, always dropped.
    maybe_prompt: &'static str,
    /// Options that pick a conversation; replaced when resuming.
    cont: &'static str,
    select: &'static str,
    maybe_select: &'static str,
    /// Subcommands that open an ordinary session; dropped.
    open: &'static str,
    /// Subcommands that pick a conversation; dropped when resuming.
    pick: &'static str,
    /// Subcommands kept in front of the session's options.
    enter: &'static str,
    /// Subcommands that run one prompt and exit; reopened interactively.
    oneshot: &'static str,
    /// Any other subcommand: the command is left as it is.
    other: &'static str,
}

const BASE: Spec = Spec {
    name: "",
    resume: Resume::None,
    bare: Bare::AfterDashes,
    switch: "",
    value: "",
    values: "",
    maybe: "",
    once: "",
    prompt: "",
    prompts: "",
    maybe_prompt: "",
    cont: "",
    select: "",
    maybe_select: "",
    open: "",
    pick: "",
    enter: "",
    oneshot: "",
    other: "",
};

const CURSOR: Spec = Spec {
    name: "cursor-agent",
    resume: Resume::Flag,
    bare: Bare::Prompt,
    switch: "--yolo -f --force --trust --plan --auto-review --approve-mcps --disable-auto-update \
             --debug --stderr -k --insecure --disable-project-configs --enable-bedrock \
             --enable-local-bedrock --authless --repo-insecure --disable-indexing \
             --disable-codebase-ref --warm-request-context --exclude-workspace-context \
             --endless-retries --retry-all-inference-errors --with-diffs",
    value: "--model --mode --sandbox --workspace --add-dir --plugin-dir --api-key --api-key-file \
            --auth-token --token-command -H --header -e --endpoint --website-url \
            --statsig-overrides --agent-endpoint --base-url --local-agent-api-key --http-version \
            --repo-endpoint --repo-http-version --dev-raw-model-slug --system-prompt --harness \
            --computer-use-coords --allowed-tools --exclude-tools --min-version \
            --conversation-group-id",
    once: "-p --print --stream-partial-output --show-thinking --printenv --single-turn",
    prompt: "--image --output-format --background-shell-timeout --conversation-history-file",
    // `-c` is Cursor's deprecated `--cloud`, so it is no `--continue` here.
    // A resumed chat reopens in its own directory, which is the worktree
    // when one was created.
    cont: "--continue --skip-worktree-setup",
    select: "--new-session-id --worktree-base",
    maybe_select: "--resume -w --worktree",
    open: "agent",
    pick: "resume ls",
    enter: "opus sonnet",
    other: "persist install-shell-integration uninstall-shell-integration shell-integration \
            record login dev-login logout mcp plugin worker status whoami models team bedrock \
            about update upgrade create-chat generate-rule rule help acp automations cloud env \
            install cleanup-install-versions set-channel get-channel repaint-debug",
    ..BASE
};

const AGY: Spec = Spec {
    name: "agy",
    resume: Resume::Flag,
    bare: Bare::Keep,
    prompt: "-i --prompt-interactive -p --print --prompt",
    cont: "-c --continue --new-project",
    select: "--resume -r --conversation",
    ..BASE
};

const CLAUDE: Spec = Spec {
    name: "claude",
    resume: Resume::Flag,
    bare: Bare::Prompt,
    switch: "--dangerously-skip-permissions --allow-dangerously-skip-permissions --verbose --ide \
             --chrome --no-chrome --strict-mcp-config --bare --safe-mode --brief \
             --disable-slash-commands --ax-screen-reader --no-session-persistence \
             --exclude-dynamic-system-prompt-sections",
    value: "--permission-mode --model --effort --agent --agents --fallback-model --settings \
            --setting-sources --system-prompt --system-prompt-file --append-system-prompt \
            --append-system-prompt-file -n --name --plugin-dir --plugin-url --debug-file \
            --max-turns --max-budget-usd --autocompact --teammate-mode --permission-prompt-tool \
            --remote-control-session-name-prefix",
    values: "--add-dir --allowedTools --allowed-tools --disallowedTools --disallowed-tools \
             --tools --mcp-config --betas --file",
    maybe: "-d --debug --remote-control --tmux",
    once: "-p --print --include-partial-messages --include-hook-events --replay-user-messages \
           --forward-subagent-text",
    prompt: "--output-format --input-format --json-schema",
    cont: "-c --continue --fork-session",
    select: "--session-id",
    maybe_select: "-r --resume -w --worktree --from-pr",
    other: "agents attach auth auto-mode config doctor gateway import install kill logs mcp \
            migrate-installer plugin plugins project respawn rm setup-token stop ultrareview \
            update upgrade",
    ..BASE
};

const CODEX: Spec = Spec {
    name: "codex",
    resume: Resume::Codex,
    bare: Bare::Prompt,
    switch: "--approve-for-me --dangerously-bypass-approvals-and-sandbox \
             --dangerously-bypass-hook-trust --full-auto --search --oss --no-alt-screen \
             --no-daemon --strict-config --cloud",
    value: "-c --config --enable --disable --remote --remote-auth-token-env --env -m --model \
            --local-provider -p --profile -s --sandbox -C --cd --add-dir -a --ask-for-approval",
    prompts: "-i --image",
    cont: "--continue --last --all --include-non-interactive --worktree",
    oneshot: "exec e",
    other: "agents review login logout mcp mcp-server plugin app-server remote-control \
            completion update doctor sandbox debug queue archive delete unarchive \
            migrate-rollouts migrate-nfs-db exec-server features help apply a cloud",
    ..BASE
};

const GROK: Spec = Spec {
    name: "grok",
    resume: Resume::Flag,
    bare: Bare::Prompt,
    switch: "--always-approve --debug --disable-web-search --fullscreen --minimal \
             --no-alt-screen --no-memory --no-plan --no-subagents --oauth",
    value: "--permission-mode -m --model --add-dir --agent --agents --allow --allowedTools \
            --allowed-tools --deny --disallowedTools --disallowed-tools --cwd --debug-file \
            --leader-socket --max-turns --reasoning-effort --effort --rules --sandbox \
            --system-prompt --system-prompt-file --system-prompt-override --tools",
    once: "--include-partial-messages --memory-flush --verbatim",
    prompt: "--prompt-file --prompt-json --json-schema --output-format",
    maybe_prompt: "-p --single",
    cont: "-c --continue --fork-session --restore-code",
    select: "-s --session-id --worktree-ref --ref",
    maybe_select: "-r --resume --fork -w --worktree",
    other: "agent clone completions dashboard doctor du disk-usage export help inspect leader \
            login logout mcp memory models plugin sessions setup trace update usage version v \
            worker worktree wrap",
    ..BASE
};

const OPENCODE: Spec = Spec {
    name: "opencode",
    bare: Bare::Directory,
    switch: "--auto --standalone -c --continue --print-logs --pure",
    value: "-s --session -m --model --agent --server --port --hostname --log-level --cors",
    prompt: "--prompt -p",
    enter: "mini",
    oneshot: "run",
    other: "upgrade update uninstall acp api debug auth mcp plugin plug models stats session \
            service reload machine pair serve web attach export import github pr completion \
            agent providers db generate",
    ..BASE
};

const PI: Spec = Spec {
    name: "pi",
    bare: Bare::Prompt,
    switch: "-c --continue -r --resume --no-session --no-tools -nt --no-builtin-tools -nbt \
             --no-extensions -ne --no-mcp --no-skills -ns --no-prompt-templates -np --no-themes \
             --no-context-files -nc --verbose --approve -a --no-approve -na --offline",
    value: "--provider --model --api-key --system-prompt --append-system-prompt --mode \
            --session --session-id --fork --session-dir --agent-dir --name -n --models --tools \
            -t --exclude-tools -xt --thinking --extension -e --skill --prompt-template --theme \
            --use-theme --tui-mode",
    once: "-p --print",
    other: "install remove uninstall update list config auth mcp",
    ..BASE
};

const GEMINI: Spec = Spec {
    name: "gemini",
    bare: Bare::Prompt,
    switch: "-y --yolo -s --sandbox -d --debug --screen-reader --raw-output \
             --accept-raw-output-risk --experimental-acp",
    value: "-m --model --approval-mode --include-directories -e --extensions --allowed-tools \
            --allowed-mcp-server-names --policy --admin-policy --session-file --session-id",
    maybe: "-r --resume",
    prompt: "-i --prompt-interactive -p --prompt -o --output-format",
    other: "mcp extensions extension skills skill hooks hook gemma",
    ..BASE
};

const QWEN: Spec = Spec {
    name: "qwen",
    value: "-m --model --approval-mode --include-directories -e --extensions --allowed-tools \
            --exclude-tools --allowed-mcp-server-names --auth-type --openai-api-key \
            --openai-base-url --system-prompt --append-system-prompt --channel --locale \
            --max-session-turns --max-wall-time --max-tool-calls --core-tools --proxy",
    switch: "-y --yolo -s --sandbox -d --debug -c --continue --screen-reader --bare --safe-mode",
    prompt: "-i --prompt-interactive -p --prompt -o --output-format --input-format",
    other: "mcp extensions channel auth hooks review serve sessions",
    ..GEMINI
};

const SPECS: &[Spec] = &[
    CURSOR,
    AGY,
    CLAUDE,
    CODEX,
    GROK,
    OPENCODE,
    Spec {
        name: "kilo",
        ..OPENCODE
    },
    PI,
    GEMINI,
    QWEN,
    Spec {
        name: "copilot",
        bare: Bare::Keep,
        prompt: "-i --interactive -p --prompt",
        ..BASE
    },
    Spec {
        name: "kimi",
        bare: Bare::Keep,
        once: "--stdin",
        prompt: "--file --output-format",
        maybe_prompt: "-p --prompt",
        ..BASE
    },
    Spec {
        name: "crush",
        bare: Bare::Keep,
        oneshot: "run",
        ..BASE
    },
    Spec {
        name: "hermes",
        bare: Bare::Keep,
        prompt: "-q --query -z --oneshot",
        ..BASE
    },
    Spec {
        name: "ori",
        bare: Bare::Keep,
        prompt: "--prompt",
        ..BASE
    },
    Spec {
        name: "omarchy-launch-openclaw",
        bare: Bare::Keep,
        prompt: "--message",
        ..BASE
    },
    Spec {
        name: "muse",
        ..BASE
    },
    Spec {
        name: "omp",
        ..BASE
    },
    Spec {
        name: "mcode",
        ..BASE
    },
    Spec {
        name: "devin",
        ..BASE
    },
    Spec {
        name: "kiro-cli",
        ..BASE
    },
    Spec {
        name: "commandcode",
        ..BASE
    },
];

fn has(list: &str, word: &str) -> bool {
    !word.is_empty() && list.split(' ').any(|w| w == word)
}

fn norm(program: &str) -> String {
    unwrap_program_name(program).to_ascii_lowercase()
}

fn spec_for(program: &str) -> Option<&'static Spec> {
    let name = match norm(program).as_str() {
        "grok-cli" => "grok".to_string(),
        other => other.to_string(),
    };
    SPECS.iter().find(|s| s.name == name)
}

/// Whether a live process's argv is the Cursor CLI. Its upstream installer
/// also links it as plain `agent`, which only the path of the bundled
/// `index.js` gives away.
pub fn is_cursor_process(argv: &[String]) -> bool {
    let Some(first) = argv.first() else {
        return false;
    };
    match norm(first).as_str() {
        "cursor-agent" => true,
        "agent" => cursor_script(argv).is_some_and(|i| argv[i].contains("cursor")),
        _ => false,
    }
}

/// Index of the bundled `index.js` in a live Cursor CLI's argv, which the
/// launcher puts after its own Node options.
fn cursor_script(argv: &[String]) -> Option<usize> {
    let i = 1 + argv
        .get(1..)?
        .iter()
        .take_while(|a| a.starts_with("--") && *a != "--")
        .count();
    let script = argv.get(i)?;
    (script.starts_with('/') && script.ends_with("/index.js")).then_some(i)
}

/// The conversation a rewritten command should reopen.
#[derive(Debug, Clone, Copy)]
pub struct LiveSession<'a> {
    /// Program name of the running agent.
    pub agent: &'a str,
    pub id: &'a str,
}

/// Rewrite a terminal's `argv`, whose own command starts at index `start`,
/// so that relaunching it does not run an agent's initial prompt again.
/// With `live`, the command also reopens that conversation. `None` when the
/// command is no known agent or needs no change.
pub fn rewrite_argv(
    argv: &[String],
    start: usize,
    live: Option<LiveSession<'_>>,
) -> Option<Vec<String>> {
    rewrite_with(argv, start, live, false)
}

/// Like [`rewrite_argv`]. With `cursor_alias`, a command named `agent` is
/// known to be the Cursor CLI.
pub fn rewrite_with(
    argv: &[String],
    start: usize,
    live: Option<LiveSession<'_>>,
    cursor_alias: bool,
) -> Option<Vec<String>> {
    let live = live
        .filter(|l| !l.id.trim().is_empty())
        .and_then(|l| spec_for(l.agent).map(|s| (s, l.id)))
        .filter(|(s, _)| s.resume != Resume::None);
    let pos = unwrap_command(argv, start)?;
    let out = match rewrite_at(argv, pos, live, cursor_alias) {
        Located::Done(out) => out,
        Located::Unknown => {
            // Some other wrapper (`nice claude`, `tmux new claude`): a live
            // conversation is proof enough that the agent runs under it.
            let (spec, _) = live?;
            let pos = (pos + 1..argv.len()).find(|&i| {
                norm(&argv[i]) == "omarchy-agent"
                    || spec_for(&argv[i]).is_some_and(|s| s.name == spec.name)
            })?;
            match rewrite_at(argv, pos, live, cursor_alias) {
                Located::Done(out) => out,
                Located::Unknown => return None,
            }
        }
    };
    (out != argv).then_some(out)
}

/// Rewrite the argv of a live agent process for relaunching it inside a
/// shell. `None` when it is no known agent.
pub fn rewrite_process_argv(argv: &[String], live: Option<LiveSession<'_>>) -> Option<Vec<String>> {
    if is_cursor_process(argv) {
        let args = &argv[cursor_script(argv).map_or(1, |i| i + 1)..];
        let id = live.filter(|l| l.agent == CURSOR.name).map(|l| l.id);
        let mut out = vec![CURSOR.name.to_string()];
        out.extend(rewrite_args(&CURSOR, args, id)?);
        return Some(out);
    }
    let spec = spec_for(argv.first()?)?;
    let mut out = vec![argv[0].clone()];
    out.extend(rewrite_args(spec, &argv[1..], None)?);
    Some(out)
}

/// Skip wrappers that only set something up and then exec the rest of
/// their arguments, returning the index of the wrapped command.
fn unwrap_command(argv: &[String], mut i: usize) -> Option<usize> {
    loop {
        let name = norm(argv.get(i)?);
        match name.as_str() {
            "env" => {
                i += 1;
                while let Some(a) = argv.get(i) {
                    if matches!(a.as_str(), "-u" | "--unset" | "-C" | "--chdir") {
                        i += 2;
                    } else if a.starts_with('-') || a.contains('=') {
                        i += 1;
                    } else {
                        break;
                    }
                }
            }
            "sh" | "bash" | "dash" | "zsh" => {
                // `sh -c '…; shift; exec "$@"' _ <title> <command…>`
                if argv.get(i + 1).map(String::as_str) != Some("-c") {
                    return Some(i);
                }
                let script = argv.get(i + 2)?.trim_end().trim_end_matches(';');
                let Some(setup) = script.trim_end().strip_suffix("exec \"$@\"") else {
                    return Some(i);
                };
                let shifts = setup
                    .split(|c: char| c == ';' || c.is_whitespace())
                    .filter(|w| *w == "shift")
                    .count();
                i += 4 + shifts;
            }
            "omarchy-agent-account-exec" | "exec" | "setsid" | "nohup" => i += 1,
            _ => return Some(i),
        }
    }
}

enum Located {
    Done(Vec<String>),
    Unknown,
}

fn rewrite_at(
    argv: &[String],
    pos: usize,
    live: Option<(&Spec, &str)>,
    cursor_alias: bool,
) -> Located {
    let program = argv[pos].as_str();
    let args = &argv[pos + 1..];
    let name = norm(program);
    let with = |head: &[String], tail: Vec<String>| {
        let mut out = argv[..pos].to_vec();
        out.extend_from_slice(head);
        out.extend(tail);
        Located::Done(out)
    };

    if name == "omarchy-agent" {
        return with(&argv[pos..=pos], rewrite_omarchy_agent(args, live));
    }
    if name == "omarchy-agent-prompt" {
        let tail: Vec<String> = args
            .iter()
            .take(1)
            .filter(|a| *a == "--inline")
            .cloned()
            .collect();
        return with(
            &["omarchy-agent".to_string()],
            rewrite_omarchy_agent(&tail, live),
        );
    }
    // Omarchy feeds Amp its prompt through a pipe.
    if matches!(name.as_str(), "sh" | "bash") {
        if let [flag, script, amp, _prompt] = args {
            if flag == "-c" && norm(amp) == "amp" && script.contains("| exec \"$0\"") {
                let flags = script
                    .rsplit_once("exec \"$0\"")
                    .map(|(_, f)| f.split_whitespace().map(str::to_string).collect())
                    .unwrap_or_default();
                return with(std::slice::from_ref(amp), flags);
            }
        }
        return Located::Unknown;
    }

    let cursor_alias = cursor_alias || live.is_some_and(|(s, _)| s.name == CURSOR.name);
    let spec = match spec_for(program) {
        Some(spec) => spec,
        None if name == "agent" && cursor_alias => &CURSOR,
        None => return Located::Unknown,
    };
    let id = live.filter(|(s, _)| s.name == spec.name).map(|(_, id)| id);

    // Omarchy's own one-shot forms reopen the way it opens these agents
    // without a prompt.
    let plain: Vec<&str> = args.iter().map(String::as_str).collect();
    match (spec.name, plain.as_slice()) {
        ("crush", ["run", _]) | ("kimi", ["--prompt", _]) => {
            return with(&argv[pos..=pos], vec!["--yolo".into()]);
        }
        ("hermes", ["chat", "--yolo", "--tui", q]) if q.starts_with("--query=") => {
            return with(&argv[pos..=pos], vec!["--yolo".into()]);
        }
        _ => {}
    }
    match rewrite_args(spec, args, id) {
        Some(tail) => with(&argv[pos..=pos], tail),
        None => Located::Done(argv.to_vec()),
    }
}

fn rewrite_omarchy_agent(args: &[String], live: Option<(&Spec, &str)>) -> Vec<String> {
    // `omarchy-agent` rejects `--session` for every other agent.
    let id = live
        .filter(|(s, _)| matches!(s.name, "agy" | "claude" | "codex"))
        .map(|(_, id)| id);
    let mut out = Vec::new();
    let mut i = 0;
    while i < args.len() {
        let a = args[i].as_str();
        let paired = matches!(
            a,
            "--prompt"
                | "--session"
                | "--agent"
                | "--account"
                | "--provider"
                | "--dir"
                | "--local-model"
        );
        let end = if paired {
            (i + 2).min(args.len())
        } else {
            i + 1
        };
        let stale =
            id.is_some() && (a == "--session" || a == "--continue" || a.starts_with("--session="));
        if a != "--prompt" && !a.starts_with("--prompt=") && !stale {
            out.extend_from_slice(&args[i..end]);
        }
        i = end;
    }
    if let Some(id) = id {
        out.push("--session".into());
        out.push(id.into());
    }
    out
}

fn is_option(a: &str) -> bool {
    a.len() > 1 && a.starts_with('-')
}

fn is_sentence(a: &str) -> bool {
    a.trim().contains(char::is_whitespace)
}

/// Encore 0.9.4 and earlier appended `--resume <id>` after `-- <prompt>`,
/// where the agent reads it as more prompt. Recover that id.
fn legacy_resume_id<'a>(spec: &Spec, rest: &'a [String]) -> Option<&'a str> {
    match rest {
        [_, .., flag, id] if spec.resume == Resume::Flag && flag == "--resume" => {
            Some(id.as_str()).filter(|id| !id.is_empty() && !is_sentence(id))
        }
        _ => None,
    }
}

fn rewrite_args(spec: &Spec, args: &[String], live: Option<&str>) -> Option<Vec<String>> {
    if spec.bare == Bare::AfterDashes {
        let end = args.iter().position(|a| a == "--").unwrap_or(args.len());
        return Some(args[..end].to_vec());
    }
    let live = live.or_else(|| {
        let dashes = args.iter().position(|a| a == "--")?;
        legacy_resume_id(spec, &args[dashes + 1..])
    });
    let resuming = live.is_some();

    let mut out: Vec<String> = Vec::new();
    let mut seen_bare = false;
    // `codex resume [id] [prompt]` kept as it is when no live id is known.
    let mut codex_wants_id = false;
    let mut i = 0;
    while i < args.len() {
        let a = args[i].as_str();
        i += 1;

        if a == "--" {
            if spec.bare == Bare::Keep {
                out.extend_from_slice(&args[i - 1..]);
            }
            break;
        }

        if !is_option(a) {
            if !seen_bare {
                seen_bare = true;
                if has(spec.other, a) {
                    return None;
                }
                if has(spec.oneshot, a) {
                    break;
                }
                if has(spec.open, a) {
                    continue;
                }
                if has(spec.enter, a) {
                    out.push(a.into());
                    continue;
                }
                if has(spec.pick, a) {
                    if !resuming {
                        out.push(a.into());
                    }
                    continue;
                }
                if spec.resume == Resume::Codex && matches!(a, "resume" | "fork") {
                    if !resuming {
                        out.push(a.into());
                        codex_wants_id = !args.iter().any(|x| x == "--last");
                    }
                    continue;
                }
            } else if codex_wants_id {
                codex_wants_id = false;
                out.push(a.into());
                continue;
            }
            let keep = match spec.bare {
                Bare::Keep => true,
                Bare::Directory => !is_sentence(a),
                Bare::Prompt | Bare::AfterDashes => false,
            };
            if keep {
                out.push(a.into());
            }
            continue;
        }

        let (flag, inline) = match a.split_once('=') {
            Some((f, _)) if a.starts_with("--") => (f, true),
            _ => (a, false),
        };
        let next = args.get(i).map(String::as_str);
        let one = usize::from(!inline && next.is_some());
        let optional = usize::from(!inline && next.is_some_and(|n| !is_option(n)));
        let several = || {
            if inline {
                return 0;
            }
            let rest = &args[i..];
            let n = rest.iter().take_while(|n| !is_option(n)).count();
            // A sentence after the first value is more likely the prompt.
            match rest[..n].iter().skip(1).position(|n| is_sentence(n)) {
                Some(stop) => stop + 1,
                None => n,
            }
        };

        let (taken, keep) = if has(spec.switch, flag) {
            (0, true)
        } else if has(spec.value, flag) {
            (one, true)
        } else if has(spec.values, flag) {
            (several(), true)
        } else if has(spec.maybe, flag) {
            (optional, true)
        } else if has(spec.once, flag) {
            (0, false)
        } else if has(spec.prompt, flag) {
            (one, false)
        } else if has(spec.prompts, flag) {
            (several(), false)
        } else if has(spec.maybe_prompt, flag) {
            (optional, false)
        } else if has(spec.cont, flag) {
            (0, !resuming)
        } else if has(spec.select, flag) {
            (one, !resuming)
        } else if has(spec.maybe_select, flag) {
            (optional, !resuming)
        } else if spec.bare == Bare::Keep {
            (0, true)
        } else {
            // An option this table does not know: a single word after it is
            // most likely its value.
            let word = next.is_some_and(|n| !is_option(n) && !is_sentence(n));
            (usize::from(!inline && word), true)
        };
        if keep {
            out.extend_from_slice(&args[i - 1..i + taken]);
        }
        i += taken;
    }

    if let Some(id) = live {
        match spec.resume {
            Resume::Flag => {
                out.push("--resume".into());
                out.push(id.into());
            }
            Resume::Codex => {
                out.splice(0..0, ["resume".to_string(), id.to_string()]);
            }
            Resume::None => {}
        }
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn v(args: &[&str]) -> Vec<String> {
        args.iter().map(|s| s.to_string()).collect()
    }

    const TITLE: &str = r#"printf "\033]2;%s\007" "$1"; shift; exec "$@""#;

    /// A window as `omarchy-launch-tui` opens it.
    fn omarchy(cmd: &[&str]) -> Vec<String> {
        let mut argv = v(&[
            "/usr/bin/foot",
            "--working-directory=/home/u/Work",
            "--app-id=org.omarchy.agent",
            "-e",
            "sh",
            "-c",
            TITLE,
            "_",
            cmd[0],
        ]);
        argv.extend(v(cmd));
        argv
    }

    fn live<'a>(agent: &'a str, id: &'a str) -> Option<LiveSession<'a>> {
        Some(LiveSession { agent, id })
    }

    /// Check a rewrite, and that applying it again changes nothing.
    #[track_caller]
    fn check(cmd: &[&str], session: Option<LiveSession<'_>>, want: &[&str]) {
        let argv = omarchy(cmd);
        let got = rewrite_argv(&argv, 4, session).unwrap_or(argv);
        assert_eq!(got[9..], v(want)[..], "{cmd:?}");
        assert_eq!(got[..9], omarchy(cmd)[..9]);
        assert_eq!(
            rewrite_argv(&got, 4, session),
            None,
            "not idempotent: {cmd:?}"
        );
        assert_eq!(rewrite_argv(&got, 4, None), None, "not idempotent: {cmd:?}");
    }

    const PROMPT: &str = "Use the encore skill. Run `encore doctor`.";

    #[test]
    fn cursor_agent_resumes_without_the_prompt() {
        let cmd = ["cursor-agent", "--yolo", "--trust", "agent", "--", PROMPT];
        check(
            &cmd,
            live("cursor-agent", "chat-1"),
            &["cursor-agent", "--yolo", "--trust", "--resume", "chat-1"],
        );
        check(&cmd, None, &["cursor-agent", "--yolo", "--trust"]);
        // A one-word prompt that names a subcommand is still a prompt.
        check(
            &["cursor-agent", "--yolo", "agent", "--", "update"],
            None,
            &["cursor-agent", "--yolo"],
        );
    }

    #[test]
    fn cursor_agent_options() {
        let s = live("cursor-agent", "new");
        check(
            &[
                "cursor-agent",
                "--model",
                "auto",
                "--resume",
                "old",
                "fix",
                "it",
            ],
            s,
            &["cursor-agent", "--model", "auto", "--resume", "new"],
        );
        check(
            &["cursor-agent", "--resume", "--trust", "--new-session-id=x"],
            s,
            &["cursor-agent", "--trust", "--resume", "new"],
        );
        check(
            &["cursor-agent", "-w", "feat", "--worktree-base", "main"],
            s,
            &["cursor-agent", "--resume", "new"],
        );
        check(
            &["cursor-agent", "resume"],
            s,
            &["cursor-agent", "--resume", "new"],
        );
        check(
            &["cursor-agent", "resume"],
            None,
            &["cursor-agent", "resume"],
        );
        check(
            &["cursor-agent", "-p", "--output-format", "json", "hi there"],
            None,
            &["cursor-agent"],
        );
        check(
            &["cursor-agent", "--future-flag", "value", PROMPT],
            None,
            &["cursor-agent", "--future-flag", "value"],
        );
        check(
            &["agent", "--yolo", PROMPT],
            s,
            &["agent", "--yolo", "--resume", "new"],
        );
        // Subcommands and unrelated programs stay as they are.
        check(
            &["cursor-agent", "mcp", "list"],
            s,
            &["cursor-agent", "mcp", "list"],
        );
        check(&["agent", "do this"], None, &["agent", "do this"]);
        check(
            &["nvim", "claude", "notes"],
            None,
            &["nvim", "claude", "notes"],
        );
        check(&["btop", "--utf-force"], None, &["btop", "--utf-force"]);
    }

    #[test]
    fn other_agents_drop_the_prompt() {
        check(
            &["claude", "--permission-mode", "auto", "--", PROMPT],
            live("claude", "s1"),
            &["claude", "--permission-mode", "auto", "--resume", "s1"],
        );
        check(
            &["claude", "--model", "opus", PROMPT],
            None,
            &["claude", "--model", "opus"],
        );
        check(
            &["claude", "--add-dir", "/a", "/b", PROMPT],
            None,
            &["claude", "--add-dir", "/a", "/b"],
        );
        check(
            &[
                "agy",
                "--dangerously-skip-permissions",
                "--conversation",
                "old",
                "--prompt-interactive",
                PROMPT,
            ],
            live("agy", "s1"),
            &["agy", "--dangerously-skip-permissions", "--resume", "s1"],
        );
        check(&["agy", "-i", PROMPT], None, &["agy"]);
        check(
            &[
                "grok",
                "--permission-mode",
                "bypassPermissions",
                "--",
                PROMPT,
            ],
            live("grok", "s1"),
            &[
                "grok",
                "--permission-mode",
                "bypassPermissions",
                "--resume",
                "s1",
            ],
        );
        check(
            &["opencode", "--auto", "--prompt", PROMPT],
            None,
            &["opencode", "--auto"],
        );
        check(&["opencode", PROMPT], None, &["opencode"]);
        check(&["opencode", "/srv/app"], None, &["opencode", "/srv/app"]);
        check(&["opencode", "run", PROMPT], None, &["opencode"]);
        check(
            &["kilo", "--auto", "--prompt=-x"],
            None,
            &["kilo", "--auto"],
        );
        check(
            &[
                "pi",
                PROMPT,
                "--extension",
                "/x.ts",
                "--provider",
                "local",
                "--model",
                "m",
            ],
            None,
            &[
                "pi",
                "--extension",
                "/x.ts",
                "--provider",
                "local",
                "--model",
                "m",
            ],
        );
        check(
            &["pi", "install", "npm:x"],
            None,
            &["pi", "install", "npm:x"],
        );
        check(
            &["copilot", "--allow-all", "--interactive", PROMPT],
            None,
            &["copilot", "--allow-all"],
        );
        check(
            &["qwen", "--yolo", "--prompt-interactive=hi"],
            None,
            &["qwen", "--yolo"],
        );
        check(&["crush", "run", PROMPT], None, &["crush", "--yolo"]);
        check(&["kimi", "--prompt", PROMPT], None, &["kimi", "--yolo"]);
        check(
            &["hermes", "chat", "--yolo", "--tui", "--query=hi"],
            None,
            &["hermes", "--yolo"],
        );
        check(
            &["ori", "code", "--interactive", "--prompt", PROMPT],
            None,
            &["ori", "code", "--interactive"],
        );
        check(
            &["devin", "--permission-mode", "dangerous", "--", PROMPT],
            None,
            &["devin", "--permission-mode", "dangerous"],
        );
        check(
            &[
                "bash",
                "-c",
                r#"printf "%s\n" "$1" | exec "$0" --dangerously-allow-all"#,
                "amp",
                PROMPT,
            ],
            None,
            &["amp", "--dangerously-allow-all"],
        );
    }

    #[test]
    fn codex_forms() {
        let s = live("codex", "new");
        check(
            &["codex", "--approve-for-me", "--", PROMPT],
            s,
            &["codex", "resume", "new", "--approve-for-me"],
        );
        check(
            &[
                "codex",
                "--approve-for-me",
                "resume",
                "--last",
                "--",
                PROMPT,
            ],
            s,
            &["codex", "resume", "new", "--approve-for-me"],
        );
        check(
            &[
                "codex",
                "--approve-for-me",
                "resume",
                "--last",
                "--",
                PROMPT,
            ],
            None,
            &["codex", "--approve-for-me", "resume", "--last"],
        );
        check(
            &["codex", "resume", "old", PROMPT],
            None,
            &["codex", "resume", "old"],
        );
        check(
            &["codex", "-c", "a=b", PROMPT],
            None,
            &["codex", "-c", "a=b"],
        );
        check(&["codex", "exec", PROMPT], None, &["codex"]);
    }

    #[test]
    fn wrappers_and_omarchy_agent() {
        let argv = v(&[
            "foot",
            "-e",
            "env",
            "-u",
            "CLAUDE_CONFIG_DIR",
            "OMARCHY_AGENT_CLAUDE_HOME=",
            "claude",
            "--permission-mode",
            "auto",
            "--",
            PROMPT,
        ]);
        let got = rewrite_argv(&argv, 2, live("claude", "s1")).unwrap();
        assert_eq!(got[..6], argv[..6]);
        assert_eq!(
            got[6..],
            v(&["claude", "--permission-mode", "auto", "--resume", "s1"])[..]
        );

        check(
            &[
                "omarchy-agent",
                "--inline",
                "--local-model",
                "m",
                "--prompt",
                PROMPT,
            ],
            None,
            &["omarchy-agent", "--inline", "--local-model", "m"],
        );
        check(
            &["omarchy-agent", "--inline", "--prompt", PROMPT],
            live("claude", "s1"),
            &["omarchy-agent", "--inline", "--session", "s1"],
        );
        check(
            &["omarchy-agent", "--inline", &format!("--prompt={PROMPT}")],
            live("claude", "s1"),
            &["omarchy-agent", "--inline", "--session", "s1"],
        );
        // omarchy-agent has no `--session` for these.
        check(
            &["omarchy-agent", "--inline", "--prompt", PROMPT],
            live("cursor-agent", "s1"),
            &["omarchy-agent", "--inline"],
        );
        check(
            &["omarchy-agent-prompt", "--inline", PROMPT],
            None,
            &["omarchy-agent", "--inline"],
        );
        check(
            &["nice", "-n", "5", "claude", PROMPT],
            live("claude", "s1"),
            &["nice", "-n", "5", "claude", "--resume", "s1"],
        );
    }

    #[test]
    fn recovers_resume_id_appended_after_the_prompt() {
        check(
            &[
                "claude",
                "--permission-mode",
                "auto",
                "--",
                PROMPT,
                "--resume",
                "s1",
            ],
            None,
            &["claude", "--permission-mode", "auto", "--resume", "s1"],
        );
    }

    #[test]
    fn live_cursor_process_argv() {
        let argv = v(&[
            "/home/u/.local/bin/agent",
            "--disable-sigusr1",
            "--use-system-ca",
            "/home/u/.local/share/cursor-agent/versions/1/index.js",
            "--yolo",
            PROMPT,
        ]);
        assert!(is_cursor_process(&argv));
        assert!(!is_cursor_process(&v(&["agent", "--yolo"])));
        assert_eq!(
            rewrite_process_argv(&argv, live("cursor-agent", "c1")),
            Some(v(&["cursor-agent", "--yolo", "--resume", "c1"]))
        );
        assert_eq!(
            rewrite_process_argv(&argv, None),
            Some(v(&["cursor-agent", "--yolo"]))
        );
        assert_eq!(rewrite_process_argv(&v(&["nvim", "x"]), None), None);
    }
}
