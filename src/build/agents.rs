//! Build's agents and their wall: no GitHub or tracker credentials, no SSH,
//! every push rewritten to fail, `.tmp/` ignored by git, and for Claude Code,
//! Antigravity and Pi no `git push`, `gh` or `wh send|share|reply`, and no
//! MCP servers.

use std::collections::BTreeMap;
use std::path::Path;

use super::config::Config;
use crate::execution::wire::Launch as WireLaunch;
use crate::review::agentcli::{self, Launch};

/// Environment variables removed from every dispatched Build `Launch`.
pub const DISPATCH_UNSET: [&str; 12] = [
    "HC_TERMINAL_ID",
    "HC_SCOPE",
    "HC_TERMINAL_SOCKET",
    "GH_TOKEN",
    "GITHUB_TOKEN",
    "GH_ENTERPRISE_TOKEN",
    "GITHUB_ENTERPRISE_TOKEN",
    "GH_HOST",
    "GIT_ASKPASS",
    "SSH_AUTH_SOCK",
    "LINEAR_API_KEY",
    "WH_LINEAR_KEY",
];

/// Build a walled `wire::Launch` for a dispatched v2 Build role.
/// Unlike legacy `argv`, puts the wall's env and unsets in `Launch.env` /
/// `Launch.unset` so `argv[0]` is the agent program itself and `cwd` is filled
/// in by the worker at activation time.
pub fn dispatched_launch(cfg: &Config, agent: &str, extra_args: &[String], effort: Option<&str>, title: &str) -> WireLaunch {
    let a = cfg.agent(agent);
    // Keep bare program names (e.g. `claude-beta`), never Studio-expanded local paths.
    let program = match a.program.as_deref() {
        Some(p) if !p.is_empty() && !p.contains('/') && !p.starts_with('~') => p.to_string(),
        _ => agent.to_string(),
    };
    let mut args: Vec<String> = match (&a.args, agent) {
        (Some(x), _) => x.clone(),
        (None, "claude") => vec!["--permission-mode".into(), "auto".into()],
        (None, "agy") => vec!["--mode".into(), "auto".into()],
        (None, "pi") => Vec::new(),
        (None, _) => [
            "--approve-for-me",
            "--no-alt-screen",
            "--disable",
            "apps",
            "-c",
            "plugins.\"github@openai-curated\".enabled=false",
            "-c",
            "sandbox_workspace_write.network_access=true",
            // No "Update now?" at start: nobody's there to answer it.
            "-c",
            "check_for_update_on_startup=false",
        ]
        .iter()
        .map(|x| x.to_string())
        .collect(),
    };
    args.extend(a.extra_args.iter().cloned());
    args.extend(extra_args.iter().cloned());
    let args = agentcli::with_effort(agent, &args, effort);

    let mut argv = vec![program];
    if agent == "claude" {
        let session = agentcli::uuid_v4();
        argv.extend(["--session-id".to_string(), session]);
        argv.extend(args);
        argv.push("--disallowedTools".into());
        for d in ["Bash(git push:*)", "Bash(gh:*)", "Bash(wh send:*)", "Bash(wh share:*)", "Bash(wh reply:*)"] {
            argv.push(d.into());
        }
        if !cfg.mcp {
            argv.push("--strict-mcp-config".into());
        }
        argv.extend(["-n".to_string(), title.to_string()]);
    } else if agent == "agy" {
        argv.extend(args);
    } else if agent == "pi" {
        argv.extend(["--session-id".to_string(), agentcli::uuid_v4()]);
        argv.extend(args);
        argv.extend(["--no-extensions".into(), "--no-approve".into()]);
        if !cfg.mcp {
            argv.push("--no-mcp".into());
        }
        argv.extend(["--name".into(), title.to_string()]);
    } else {
        argv.extend(args);
    }
    let disable_codex_mcp = !matches!(agent, "claude" | "agy" | "pi") && !cfg.mcp;

    let never = "wheelhouse-agents-never-push:///";
    let instead = format!("url.{never}.pushInsteadOf");
    let git_cfg = [("remote.origin.pushurl", never), ("credential.helper", ""), (instead.as_str(), "https://"), (instead.as_str(), "git@"), (instead.as_str(), "ssh://")];
    let mut env = BTreeMap::new();
    env.insert("GH_TOKEN".into(), agentcli::NO_TOKEN.into());
    env.insert("GITHUB_TOKEN".into(), agentcli::NO_TOKEN.into());
    env.insert("GH_CONFIG_DIR".into(), ".tmp/gh-empty".into());
    env.insert("GIT_TERMINAL_PROMPT".into(), "0".into());
    env.insert("GIT_SSH_COMMAND".into(), "false".into());
    env.insert("GIT_CONFIG_COUNT".into(), git_cfg.len().to_string());
    for (i, (k, v)) in git_cfg.iter().enumerate() {
        env.insert(format!("GIT_CONFIG_KEY_{i}"), (*k).to_string());
        env.insert(format!("GIT_CONFIG_VALUE_{i}"), (*v).to_string());
    }

    WireLaunch { argv, env, unset: DISPATCH_UNSET.iter().map(|s| s.to_string()).collect(), cwd: String::new(), then_deliver: None, token: false, disable_codex_mcp }
}

/// The pane's program: `env` with the wall up (Review's and Build's are one).
pub fn env_wall(cfg: &Config, wt: &Path) -> Vec<String> {
    agentcli::env_wrapper(wt, &cfg.path_dirs)
}

pub struct Spec<'a> {
    pub agent: &'a str,
    pub extra_args: &'a [String],
    pub resume: Option<&'a str>,
    pub worktree: &'a Path,
    pub checkout: &'a Path,
    pub effort: Option<&'a str>,
    pub title: &'a str,
}

pub fn argv(cfg: &Config, s: &Spec) -> Launch {
    let a = cfg.agent(s.agent);
    let program = a.program.as_deref().map(|p| crate::paths::expand(p).display().to_string()).unwrap_or_else(|| s.agent.to_string());
    let mut args: Vec<String> = match (&a.args, s.agent) {
        (Some(x), _) => x.clone(),
        (None, "claude") => vec!["--permission-mode".into(), "auto".into()],
        (None, "agy") => vec!["--mode".into(), "auto".into()],
        (None, "pi") => Vec::new(),
        (None, _) => [
            "--approve-for-me",
            "--no-alt-screen",
            "--disable",
            "apps",
            "-c",
            "plugins.\"github@openai-curated\".enabled=false",
            "-c",
            "sandbox_workspace_write.network_access=true",
            // No "Update now?" at start: nobody's there to answer it.
            "-c",
            "check_for_update_on_startup=false",
        ]
        .iter()
        .map(|x| x.to_string())
        .collect(),
    };
    args.extend(a.extra_args.iter().cloned());
    args.extend(s.extra_args.iter().cloned());
    let args = agentcli::with_effort(s.agent, &args, s.effort);
    // Commits land in the checkout's .git; the package caches are shared.
    let gitdir = s.checkout.join(".git");
    let caches: Vec<String> = std::iter::once(crate::review::cache_dir()).chain(cfg.caches.iter().filter(|c| c.exists()).cloned()).map(|c| c.display().to_string()).collect();
    let mut argv = env_wall(cfg, s.worktree);
    if s.agent == "pi" {
        // Pi takes no folders (it reads and writes wherever you can), and
        // asks before nothing: the wall refuses these.
        let deny = ["git push", "gh", "wh send", "wh share", "wh reply"];
        return agentcli::pi_launch(argv, program, args, s.worktree, s.resume, &deny, cfg.mcp, s.title);
    }
    argv.push(program.clone());
    if s.agent == "claude" {
        let session = s.resume.map(str::to_string).unwrap_or_else(agentcli::uuid_v4);
        argv.extend([if s.resume.is_some() { "--resume" } else { "--session-id" }.to_string(), session.clone()]);
        argv.extend(args);
        argv.extend(["--add-dir".to_string(), gitdir.display().to_string()]);
        argv.extend(["--settings".to_string(), serde_json::json!({ "permissions": { "additionalDirectories": caches } }).to_string()]);
        argv.push("--disallowedTools".into());
        for d in ["Bash(git push:*)", "Bash(gh:*)", "Bash(wh send:*)", "Bash(wh share:*)", "Bash(wh reply:*)"] {
            argv.push(d.into());
        }
        if !cfg.mcp {
            argv.push("--strict-mcp-config".into());
        }
        argv.extend(["-n".to_string(), s.title.to_string()]);
        Launch { argv, session: Some(session) }
    } else if s.agent == "agy" {
        if let Some(id) = s.resume {
            argv.extend(["--conversation".to_string(), id.to_string()]);
        }
        argv.extend(args);
        for d in std::iter::once(gitdir.display().to_string()).chain(caches) {
            argv.extend(["--add-dir".to_string(), d]);
        }
        // agy matches `command(…)` by whole-word prefix and takes no glob:
        // `command(git push*)` would never match `git push`.
        let mut deny = vec!["command(git push)", "command(gh)", "command(wh send)", "command(wh share)", "command(wh reply)"];
        if !cfg.mcp {
            deny.push("mcp(*)");
        }
        argv.extend(["--settings".to_string(), agentcli::agy_settings(s.worktree, serde_json::json!({ "deny": deny }))]);
        Launch { argv, session: s.resume.map(str::to_string) }
    } else {
        if let Some(t) = s.resume {
            argv.extend(["resume".to_string(), t.to_string()]);
        }
        argv.extend(args);
        if !cfg.mcp {
            argv.extend(agentcli::codex_mcp_off(&program));
        }
        // A resumed Codex takes its folders as config, not --add-dir.
        let dirs: Vec<std::path::PathBuf> = std::iter::once(gitdir).chain(caches.into_iter().map(Into::into)).collect();
        argv.extend(agentcli::codex_dirs(s.resume.is_some(), dirs.iter().map(|d| d.as_path())));
        argv.extend(["-C".to_string(), s.worktree.display().to_string()]);
        Launch { argv, session: s.resume.map(str::to_string) }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_codex_builder_never_stops_to_offer_an_update() {
        let rc = crate::review::config::from_value("/x".into(), json!({ "repos": { "o/api": { "checkout": "/src/api" } } })).unwrap();
        let cfg = super::super::config::from_value(None, json!({}), Some(&rc)).unwrap();
        let spec = Spec {
            agent: "codex",
            extra_args: &[],
            resume: None,
            worktree: Path::new("/w/D-1"),
            checkout: Path::new("/src/api"),
            effort: None,
            title: "wheelhouse build D-1 builder",
        };
        assert!(argv(&cfg, &spec).argv.join(" ").contains("-c check_for_update_on_startup=false"));
        let d = dispatched_launch(&cfg, "codex", &[], None, "t");
        assert!(d.argv.join(" ").contains("-c check_for_update_on_startup=false"), "{:?}", d.argv);
    }

    #[test]
    fn a_builder_starts_behind_the_wall() {
        let rc = crate::review::config::from_value("/x".into(), json!({ "repos": { "o/api": { "checkout": "/src/api" } } })).unwrap();
        let cfg = super::super::config::from_value(None, json!({}), Some(&rc)).unwrap();
        let l = argv(
            &cfg,
            &Spec {
                agent: "claude",
                extra_args: &[],
                resume: None,
                worktree: Path::new("/w/D-1"),
                checkout: Path::new("/src/api"),
                effort: Some("high"),
                title: "wheelhouse build D-1 builder",
            },
        );
        let a = l.argv.join(" ");
        assert!(a.starts_with("env -u LINEAR_API_KEY -u WH_LINEAR_KEY -u SSH_AUTH_SOCK GH_TOKEN=wheelhouse-wall-no-token GITHUB_TOKEN=wheelhouse-wall-no-token PATH="), "{a}");
        assert!(a.contains("GIT_SSH_COMMAND=false GIT_CONFIG_COUNT=6 GIT_CONFIG_KEY_0=remote.origin.pushurl GIT_CONFIG_VALUE_0=wheelhouse-agents-never-push:///"), "{a}");
        assert!(a.contains("GIT_CONFIG_KEY_2=url.wheelhouse-agents-never-push:///.pushInsteadOf GIT_CONFIG_VALUE_2=https://"), "{a}");
        assert!(a.contains("--effort high --add-dir /src/api/.git --settings"), "{a}");
        assert!(a.contains("--disallowedTools Bash(git push:*) Bash(gh:*) Bash(wh send:*) Bash(wh share:*) Bash(wh reply:*) --strict-mcp-config -n"), "{a}");

        let agy = argv(
            &cfg,
            &Spec {
                agent: "agy",
                extra_args: &[],
                resume: Some("conv-42"),
                worktree: Path::new("/w/D-1"),
                checkout: Path::new("/src/api"),
                effort: Some("high"),
                title: "wheelhouse build D-1 builder",
            },
        );
        let a = agy.argv.join(" ");
        assert!(a.contains("agy --conversation conv-42 --mode auto --effort high --add-dir /src/api/.git"), "{a}");
        assert!(a.contains("command(git push)") && a.contains("command(gh)") && !a.contains("command(gh *)") && a.contains("mcp(*)"), "{a}");
        let i = agy.argv.iter().position(|x| x == "--settings").unwrap();
        let s: serde_json::Value = serde_json::from_str(&agy.argv[i + 1]).unwrap();
        assert_eq!(s["trustedWorkspaces"], serde_json::json!(["/w/D-1"]), "{s}");
    }

    #[test]
    fn a_resumed_codex_builder_takes_its_folders_as_config() {
        let rc = crate::review::config::from_value("/x".into(), json!({ "repos": { "o/api": { "checkout": "/src/api" } } })).unwrap();
        let cfg = super::super::config::from_value(None, json!({ "builder": "codex" }), Some(&rc)).unwrap();
        let spec = |resume| Spec { agent: "codex", extra_args: &[], resume, worktree: Path::new("/w/D-1"), checkout: Path::new("/src/api"), effort: None, title: "t" };
        let a = argv(&cfg, &spec(None)).argv.join(" ");
        assert!(a.contains(" --add-dir /src/api/.git --add-dir "), "{a}");
        let a = argv(&cfg, &spec(Some("thread-1"))).argv.join(" ");
        assert!(a.contains("codex resume thread-1 "), "{a}");
        assert!(!a.contains("--add-dir"), "Codex quits on --add-dir when it resumes: {a}");
        assert!(a.contains(r#" -c sandbox_workspace_write.writable_roots=["/src/api/.git","#), "{a}");
        assert!(a.ends_with(" -C /w/D-1"), "{a}");
    }

    #[test]
    fn a_pi_builder_is_walled_by_its_extension() {
        let rc = crate::review::config::from_value("/x".into(), json!({ "repos": { "o/api": { "checkout": "/src/api" } } })).unwrap();
        let cfg = super::super::config::from_value(None, json!({ "builder": "pi" }), Some(&rc)).unwrap();
        let spec = |resume| Spec {
            agent: "pi",
            extra_args: &[],
            resume,
            worktree: Path::new("/w/D-1"),
            checkout: Path::new("/src/api"),
            effort: Some("high"),
            title: "wheelhouse build D-1 builder",
        };
        let l = argv(&cfg, &spec(None));
        let a = l.argv.join(" ");
        assert!(a.contains("GIT_SSH_COMMAND=false"), "{a}");
        let deny = l.argv.iter().find_map(|x| x.strip_prefix("WH_PI_DENY=")).unwrap();
        assert_eq!(serde_json::from_str::<Vec<String>>(deny).unwrap(), ["git push", "gh", "wh send", "wh share", "wh reply"]);
        assert!(a.contains(&format!("pi --session-id {} --session-dir ", l.session.as_deref().unwrap())), "{a}");
        assert!(a.contains("--w-D-1-- "), "the worktree's session folder: {a}");
        assert!(a.contains(" --thinking high --no-extensions --no-approve --no-mcp -e "), "{a}");
        assert!(a.ends_with("pi-wall.ts --name wheelhouse build D-1 builder"), "{a}");
        assert_eq!(argv(&cfg, &spec(Some("s-9"))).session.as_deref(), Some("s-9"));
        // `wall = { mcp = true }` lets a builder's MCP servers back in.
        let open = super::super::config::from_value(None, json!({ "builder": "pi", "wall": { "mcp": true } }), Some(&rc)).unwrap();
        let a = argv(&open, &spec(None)).argv.join(" ");
        assert!(!a.contains("--no-mcp"), "{a}");
        // Pi's MCP is a built-in extension, which --no-extensions would take.
        assert!(a.contains("--no-extensions --no-approve -e builtin:mcp -e "), "{a}");
    }

    #[test]
    fn dispatched_launch_strips_studio_paths_and_defers_codex_mcp_to_worker() {
        let rc = crate::review::config::from_value(
            "/x".into(),
            json!({
                "repos": { "o/api": { "checkout": "/src/api" } },
                "agents": {
                    "claude": { "program": "/Users/studio/.local/bin/claude" },
                    "codex": { "program": "~/bin/codex" },
                    "pi": { "program": "pi-beta" },
                },
            }),
        )
        .unwrap();
        let cfg = super::super::config::from_value(None, json!({}), Some(&rc)).unwrap();

        let cl = dispatched_launch(&cfg, "claude", &[], None, "t");
        assert_eq!(cl.argv[0], "claude", "Studio absolute path must not leak into Launch.argv[0]");
        assert!(!cl.disable_codex_mcp);
        assert!(!serde_json::to_string(&cl).unwrap().contains("disable_codex_mcp"), "false flag omitted for wire compat");

        let pi = dispatched_launch(&cfg, "pi", &[], None, "t");
        assert_eq!(pi.argv[0], "pi-beta", "bare command name is preserved");
        assert!(!pi.disable_codex_mcp);

        let mut cx = dispatched_launch(&cfg, "codex", &[], None, "t");
        assert_eq!(cx.argv[0], "codex", "Studio tilde path must not leak into Launch.argv[0]");
        assert!(cx.disable_codex_mcp, "codex with wall mcp=false defers MCP disable to worker");
        assert!(serde_json::to_string(&cx).unwrap().contains("\"disable_codex_mcp\":true"));
        assert!(!cx.argv.iter().any(|a| a.contains("mcp_servers")), "control plane must not bake Studio MCP flags into argv");

        // Worker-side activation applies its own resolved codex_mcp_off flags and clears the bit.
        crate::worker::local::apply_codex_mcp_off(&mut cx, vec!["--disable".into(), "plugins".into(), "-c".into(), "mcp_servers.local_srv.enabled=false".into()]);
        assert!(!cx.disable_codex_mcp);
        assert!(cx.argv.contains(&"mcp_servers.local_srv.enabled=false".to_string()));

        // wall = { mcp = true } leaves disable_codex_mcp false.
        let open = super::super::config::from_value(None, json!({ "wall": { "mcp": true } }), Some(&rc)).unwrap();
        assert!(!dispatched_launch(&open, "codex", &[], None, "t").disable_codex_mcp);
    }
}
