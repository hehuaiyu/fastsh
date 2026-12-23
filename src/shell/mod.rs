mod batch;
mod exec;
pub(crate) mod fence;
mod fs_ops;
mod preprocess;
pub(crate) mod search;
mod text_ops;

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;

pub use batch::{run_batch, run_batch_with_opts_cancel, run_batch_with_root};
#[allow(unused_imports)]
pub use batch::run_batch_with_opts;
pub(crate) use exec::{dispatch_subcommand_raw, lookup_env_ci, write_pipes_async, SubcommandOutput, MAX_TIMEOUT_MS};
#[allow(unused_imports)]
pub use exec::run_command_with_root;
#[cfg(test)]
#[allow(unused_imports)]
pub use exec::run_cli_command_with_root;
pub use exec::{
    is_builtin_name, run_cli_command_with_root_and_stdin, run_command,
    run_command_with_root_cancel, CliStdinMode,
};
pub(crate) use fence::{
    check_path_within_clean_root, check_path_within_root_access, paths_equal_ci,
    raw_implies_dir_target, validate_safe_write_path_components, ExecCtx, PathAccess,
};
#[allow(unused_imports)]
pub(crate) use fence::resolve_arg_path;
pub use fence::{
    canonicalize_clean, check_path_within_root, normalize_windows_path, resolve_cwd,
    resolve_root_dir,
};
pub(crate) use fs_ops::{
    arg_strings, format_path_display, read_text_inputs, stdin_is_connected, utc_ymdhms_from_secs,
};
pub use preprocess::preprocess_command;
pub(crate) use text_ops::{
    read_text_inputs_with_eol, RegexClassMode, RegexClassState,
};
#[allow(unused_imports)]
pub(crate) use text_ops::split_lines_with_eol;

/// Cancellation handle wired to MCP `RequestContext.ct` or batch cancellation.
#[derive(Clone, Default)]
pub struct CancelHandle {
    cancelled: Arc<AtomicBool>,
    notify: Arc<tokio::sync::Notify>,
}

impl CancelHandle {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn cancel(&self) {
        self.cancelled.store(true, Ordering::Release);
        self.notify.notify_waiters();
    }

    pub fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::Acquire)
    }

    pub async fn cancelled(&self) {
        loop {
            let notified = self.notify.notified();
            if self.is_cancelled() {
                return;
            }
            notified.await;
        }
    }
}

/// Execution telemetry collected during a shell run.
#[derive(Debug, Clone)]
pub struct SourceRef {
    pub url: String,
    pub cache_path: Option<PathBuf>,
    pub kind: String,
    pub query: Option<String>,
    pub keep_links: bool,
    pub filtered: bool,
}

#[derive(Debug, Default)]
pub(crate) struct ExecMeta {
    pub web_tag: Option<String>,
    pub hint: Option<String>,
    pub source_ref: Option<SourceRef>,
    pub fallback_pref: Option<crate::encoding::FallbackPreference>,
    pub raw_stdout_bytes: Option<Vec<u8>>,
}

#[derive(Debug, Default)]
pub struct ExecStats {
    pub used_builtin: AtomicBool,
    pub used_external: AtomicBool,
    pub reaped_helpers: AtomicUsize,
    pub timed_out: AtomicBool,
    pub abort_flag: AtomicBool,
    pub(crate) arith_failed: AtomicBool,
    pub(crate) ephemeral: bool,
    pub(crate) meta: parking_lot::Mutex<ExecMeta>,
    pub(crate) lossy_replacements: AtomicUsize,
    pub web_raw_bytes: AtomicUsize,
    pub web_hits: AtomicUsize,
    pub web_cached_hits: AtomicUsize,
}

/// Output of a single `run_command` execution.
#[derive(Debug, Clone)]
pub struct RunOutput {
    pub stdout: String,
    /// Original raw bytes for binary stdout on CLI `fastsh run` so non-TTY redirects
    /// pass binary streams through without UTF-8 `U+FFFD` corruption.
    pub raw_stdout_bytes: Option<Vec<u8>>,
    pub stderr: String,
    pub exit_code: i32,
    pub elapsed_ms: u128,
    pub elapsed_us: u128,
    pub used_builtin: bool,
    pub used_external: bool,
    pub reaped_helpers: usize,
    pub timed_out: bool,
    pub web_tag: Option<String>,
    pub hint: Option<String>,
    pub source_ref: Option<SourceRef>,
    pub web_raw_bytes: usize,
    pub web_hits: usize,
    pub web_cached_hits: usize,
}

impl RunOutput {
    pub fn timing_footer(&self) -> String {
        let time_str = if self.web_tag.is_some() && self.elapsed_us < 1000 {
            format!("{:.1}ms", self.elapsed_us as f64 / 1000.0)
        } else {
            format!("{}ms", self.elapsed_ms)
        };
        let label = match (&self.web_tag, self.used_builtin, self.used_external) {
            (Some(tag), _, false) => tag.clone(),
            (_, _, false) => "built-in".to_string(),
            (_, false, true) => "external".to_string(),
            (_, true, true) => "mixed".to_string(),
        };
        let mut parts = vec![time_str, label];
        if self.reaped_helpers == 1 {
            parts.push("closed 1 background helper".to_string());
        } else if self.reaped_helpers > 1 {
            parts.push(format!("closed {} background helpers", self.reaped_helpers));
        }
        if let Some(ref h) = self.hint {
            if !h.is_empty() {
                parts.push(h.clone());
            }
        }
        if self.timed_out {
            parts.push("timed out".to_string());
        } else if self.exit_code != 0 {
            parts.push(format!("exit {}", self.exit_code));
        }
        format!("[{}]", parts.join(" · "))
    }

    pub fn format_output(&self) -> String {
        let mut out = String::new();
        if !self.stdout.is_empty() {
            out.push_str(&self.stdout);
            if !out.ends_with('\n') {
                out.push('\n');
            }
        }
        if !self.stderr.is_empty() {
            if !out.is_empty() {
                out.push_str("[stderr]\n");
            }
            out.push_str(&self.stderr);
            if !out.ends_with('\n') {
                out.push('\n');
            }
        }
        out.push_str(&self.timing_footer());
        out
    }
}

/// Single job in a `run_batch` fan-out or DAG.
#[derive(Debug, Clone)]
pub struct BatchJob {
    pub id: Option<String>,
    pub cmd: String,
    pub cwd: Option<String>,
    pub timeout_ms: Option<u64>,
    pub after: Vec<String>,
    pub after_any: Vec<String>,
    pub reserve_output_bytes: Option<usize>,
}

/// Result of a `run_batch` execution.
#[derive(Debug, Clone)]
pub struct BatchOutput {
    pub results: Vec<Result<RunOutput, String>>,
    pub total_elapsed_ms: u128,
}

impl BatchOutput {
    pub fn format_output(&self, cmds: &[BatchJob]) -> String {
        let mut out = String::new();
        let mut builtin_count = 0usize;
        let mut external_count = 0usize;
        let mut error_count = 0usize;

        for (i, (job, res)) in cmds.iter().zip(self.results.iter()).enumerate() {
            if i > 0 {
                out.push_str("\n\n");
            }
            out.push_str(&format!("=== [{}] {} ===\n", i + 1, job.cmd));
            match res {
                Ok(run) => {
                    if run.used_external {
                        external_count += 1;
                    } else {
                        builtin_count += 1;
                    }
                    if run.exit_code != 0 || run.timed_out {
                        error_count += 1;
                    }
                    out.push_str(&run.format_output());
                }
                Err(err) => {
                    error_count += 1;
                    out.push_str(&format!("error: {err}\n[0ms · error]"));
                }
            }
        }

        let total = self.results.len();
        let mut footer_parts = vec![
            format!("{}ms", self.total_elapsed_ms),
            format!("{total} jobs"),
        ];
        if external_count == 0 {
            footer_parts.push(format!("{builtin_count} built-in"));
        } else if builtin_count == 0 {
            footer_parts.push(format!("{external_count} external"));
        } else {
            footer_parts.push(format!("{builtin_count} built-in, {external_count} external"));
        }
        if error_count > 0 {
            footer_parts.push(format!("{error_count} failed"));
        }
        out.push_str(&format!("\n\n[{}]", footer_parts.join(" · ")));
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::time::{Duration, Instant};

    use grep_regex::RegexMatcherBuilder;

    use crate::encoding::EncodingMode;
    use crate::workspace_cache::{self, CachedFileEntry};

    #[test]
    fn preprocess_double_quoted_spaces_and_special_dirs() {
        assert_eq!(
            preprocess_command(r#"ls "C:\Profiles\Jane Doe\.cargo\bin\fastsh.exe""#),
            r#"ls "C:/Profiles/Jane Doe/.cargo/bin/fastsh.exe""#
        );
        assert_eq!(
            preprocess_command(r#"cat "C:\Program Files (x86)\Foo\$bar\baz.txt""#),
            r#"cat "C:/Program Files (x86)/Foo/$bar/baz.txt""#
        );
    }

    #[test]
    fn preprocess_preserves_flags_and_quotes() {
        assert_eq!(preprocess_command("cmd /c echo ok"), "cmd /c echo ok");
        assert_eq!(
            preprocess_command("/f/work/repos/fastsh"),
            "F:/work/repos/fastsh"
        );
        assert_eq!(
            preprocess_command(r#"echo "it's F:\a\b""#),
            r#"echo "it's F:/a/b""#
        );
        assert_eq!(
            preprocess_command(r#"echo 'C:\keep\single\quotes'"#),
            r#"echo 'C:\keep\single\quotes'"#
        );
    }

    #[test]
    fn root_fence_allows_inside_and_blocks_escapes() {
        let base = std::env::temp_dir().join(format!("fastsh_root_unit_{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        let root = base.join("repo");
        let sibling = base.join("repo2");
        fs::create_dir_all(root.join("sub")).unwrap();
        fs::create_dir_all(&sibling).unwrap();

        let clean_root = canonicalize_clean(&root).unwrap();
        assert!(check_path_within_root(&clean_root, &clean_root.join("sub\\new.txt")).is_ok());
        assert!(check_path_within_root(&clean_root, &clean_root.join("sub\\..\\ok.txt")).is_ok());
        assert!(check_path_within_root(&clean_root, &clean_root.join("..\\repo2\\secret.txt")).is_err());
        assert!(check_path_within_root(&clean_root, &sibling).is_err());

        let _ = fs::remove_dir_all(&base);
    }

    #[tokio::test]
    async fn root_fence_blocks_mutating_builtins_and_cwd_escape() {
        let base = std::env::temp_dir().join(format!("fastsh_root_async_{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        let root = base.join("sandbox");
        let outside = base.join("outside");
        fs::create_dir_all(&root).unwrap();
        fs::create_dir_all(&outside).unwrap();

        let out_cwd = run_command_with_root("pwd", Some(&outside.to_string_lossy()), None, Some(&root))
            .await
            .unwrap();
        assert_eq!(out_cwd.exit_code, 1);
        assert!(out_cwd.stderr.contains("blocked by --root"));

        let out_mkdir = run_command_with_root("mkdir ../escape_dir", None, None, Some(&root))
            .await
            .unwrap();
        assert_eq!(out_mkdir.exit_code, 1);
        assert!(out_mkdir.stderr.contains("blocked by --root"));
        assert!(!base.join("escape_dir").exists());

        let out_cd = run_command_with_root("cd .. && pwd", None, None, Some(&root))
            .await
            .unwrap();
        assert_eq!(out_cd.exit_code, 1);
        assert!(out_cd.stderr.contains("blocked by --root"));

        let out_fetch = run_command_with_root(
            "fetch https://example.com -o ../escaped.bin",
            None,
            None,
            Some(&root),
        )
        .await
        .unwrap();
        assert_eq!(out_fetch.exit_code, 1);
        assert!(out_fetch.stderr.contains("blocked by --root"));

        let _ = fs::remove_dir_all(&base);
    }

    #[tokio::test]
    async fn glue_builtins_sort_uniq_sed_diff_work() {
        let base = std::env::temp_dir().join(format!("fastsh_glue_test_{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&base).unwrap();
        let cwd_str = base.to_string_lossy().into_owned();

        fs::write(base.join("nums.txt"), "10\n2\n1\n2\n").unwrap();
        let res_sort = run_command("cat nums.txt | sort -rn -u", Some(&cwd_str), None)
            .await
            .unwrap();
        assert_eq!(res_sort.exit_code, 0);
        assert_eq!(res_sort.stdout.lines().collect::<Vec<_>>(), vec!["10", "2", "1"]);

        fs::write(base.join("dups.txt"), "a\na\nb\nc\nc\n").unwrap();
        let res_uniq = run_command("cat dups.txt | uniq -d", Some(&cwd_str), None)
            .await
            .unwrap();
        assert_eq!(res_uniq.stdout.trim(), "a\nc");

        fs::write(base.join("lines.txt"), "one\ntwo\nthree\nfour\n").unwrap();
        let res_sed1 = run_command("cat lines.txt | sed -n '2,3p'", Some(&cwd_str), None)
            .await
            .unwrap();
        assert_eq!(res_sed1.stdout.trim(), "two\nthree");

        fs::write(base.join("foo.txt"), "foo 123\nfoo 456\n").unwrap();
        let res_sed2 = run_command(
            "cat foo.txt | sed 's|foo \\([0-9]*\\)|bar:\\1|g'",
            Some(&cwd_str),
            None,
        )
        .await
        .unwrap();
        assert_eq!(res_sed2.stdout.trim(), "bar:123\nbar:456");

        let res_sed2_ext = run_command(
            "cat foo.txt | sed -E 's|foo ([0-9]*)|baz:\\1|g'",
            Some(&cwd_str),
            None,
        )
        .await
        .unwrap();
        assert_eq!(res_sed2_ext.stdout.trim(), "baz:123\nbaz:456");

        fs::write(base.join("del.txt"), "keep\ndrop\nkeep2\n").unwrap();
        let res_sed3 = run_command("cat del.txt | sed '2d'", Some(&cwd_str), None)
            .await
            .unwrap();
        assert_eq!(res_sed3.stdout.trim(), "keep\nkeep2");

        fs::write(base.join("a.txt"), "alpha\nbeta\ngamma\n").unwrap();
        fs::write(base.join("b.txt"), "alpha\nBETA2\ngamma\n").unwrap();
        let res_diff_same = run_command("diff -u a.txt a.txt", Some(&cwd_str), None)
            .await
            .unwrap();
        assert_eq!(res_diff_same.exit_code, 0);
        assert!(res_diff_same.stdout.is_empty());

        let res_diff_chg = run_command("diff -u a.txt b.txt", Some(&cwd_str), None)
            .await
            .unwrap();
        assert_eq!(res_diff_chg.exit_code, 1);
        assert!(res_diff_chg.stdout.contains("-beta"));
        assert!(res_diff_chg.stdout.contains("+BETA2"));

        let res_diff_miss = run_command("diff a.txt missing.txt", Some(&cwd_str), None)
            .await
            .unwrap();
        assert_eq!(res_diff_miss.exit_code, 2);

        let _ = fs::remove_dir_all(&base);
    }

    #[tokio::test]
    async fn piped_rg_counts_gitignore_without_git_and_devnull_work() {
        let base = std::env::temp_dir().join(format!("fastsh_v2_rg_test_{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(base.join("src")).unwrap();
        fs::create_dir_all(base.join("ignored_dir")).unwrap();
        fs::write(base.join(".gitignore"), "ignored_dir/\n").unwrap();
        fs::write(base.join("src/a.rs"), "pub fn alpha() {}\nfn beta() {}\n").unwrap();
        fs::write(base.join("ignored_dir/b.rs"), "pub fn alpha() {}\n").unwrap();
        let cwd_str = base.to_string_lossy().into_owned();

        let piped = run_command("cat src/a.rs | rg alpha", Some(&cwd_str), None)
            .await
            .unwrap();
        assert_eq!(piped.exit_code, 0);
        assert_eq!(piped.stdout.trim(), "pub fn alpha() {}");

        let no_lnum = run_command("rg -N beta src/a.rs", Some(&cwd_str), None)
            .await
            .unwrap();
        assert_eq!(no_lnum.exit_code, 0);
        assert_eq!(no_lnum.stdout.trim(), "fn beta() {}");

        let only = run_command("rg -o \"fn [a-z]+\" src/a.rs", Some(&cwd_str), None)
            .await
            .unwrap();
        assert_eq!(only.exit_code, 0);
        assert!(only.stdout.contains("fn alpha"));
        assert!(!only.stdout.contains("()"));

        let counts = run_command(
            "rg --counts -F -e \"fn alpha\" -e \"fn beta\" .",
            Some(&cwd_str),
            None,
        )
        .await
        .unwrap();
        assert_eq!(counts.exit_code, 0);
        assert!(counts.stdout.contains("fn alpha\t1"));
        assert!(counts.stdout.contains("fn beta\t1"));

        let fd_res = run_command("fd -t f .", Some(&cwd_str), None)
            .await
            .unwrap();
        assert!(fd_res.stdout.contains("src/a.rs"));
        assert!(!fd_res.stdout.contains("ignored_dir/b.rs"));

        let null_res = run_command("echo secret > /dev/null && echo ok", Some(&cwd_str), None)
            .await
            .unwrap();
        assert_eq!(null_res.exit_code, 0);
        assert_eq!(null_res.stdout.trim(), "ok");

        workspace_cache::global().unwatch_root(&base);
        let _ = fs::remove_dir_all(&base);
    }

    #[tokio::test]
    async fn new_builtins_cut_tr_xargs_awk_jq_outline_slice_sed_sort_work() {
        let base = std::env::temp_dir().join(format!("fastsh_v2_bi_test_{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&base).unwrap();
        fs::write(
            base.join("app.log"),
            "ip=1.1.1.1 status=500 path=/a\nip=2.2.2.2 status=200 path=/b\nip=1.1.1.1 status=500 path=/a\n",
        )
        .unwrap();
        fs::write(
            base.join("data.json"),
            r#"[{"name":"a","n":10},{"name":"b","n":50}]"#,
        )
        .unwrap();
        fs::write(
            base.join("code.rs"),
            "pub struct Foo {\n    x: i32,\n}\npub fn run_it() -> i32 {\n    42\n}\n",
        )
        .unwrap();
        let cwd_str = base.to_string_lossy().into_owned();

        let cut_tr = run_command("echo a:B:c | cut -d: -f2 | tr A-Z a-z", Some(&cwd_str), None)
            .await
            .unwrap();
        assert_eq!(cut_tr.stdout.trim(), "b");

        let xargs_res = run_command("fd -e rs . | xargs wc -l", Some(&cwd_str), None)
            .await
            .unwrap();
        assert_eq!(xargs_res.exit_code, 0);
        assert!(xargs_res.stdout.contains("code.rs"));

        let awk_res = run_command(
            "awk '/status=500/ { c[$1]++ } END { for (k in c) print k, c[k] }' app.log",
            Some(&cwd_str),
            None,
        )
        .await
        .unwrap();
        assert_eq!(awk_res.exit_code, 0);
        assert!(awk_res.stdout.contains("ip=1.1.1.1 2"));

        let jq_res = run_command("jq -r '.[] | select(.n > 20) | .name' data.json", Some(&cwd_str), None)
            .await
            .unwrap();
        assert_eq!(jq_res.stdout.trim(), "b");

        let out_res = run_command("outline code.rs", Some(&cwd_str), None).await.unwrap();
        assert!(out_res.stdout.contains("code.rs:1: pub struct Foo"));
        assert!(out_res.stdout.contains("code.rs:4: pub fn run_it() -> i32"));

        let slice_res = run_command("slice code.rs:4-6", Some(&cwd_str), None).await.unwrap();
        assert!(slice_res.stdout.contains("4: pub fn run_it() -> i32"));
        assert!(slice_res.stdout.contains("5:     42"));

        let sed_i = run_command("sed -i 's/42/99/' code.rs && cat code.rs", Some(&cwd_str), None)
            .await
            .unwrap();
        assert!(sed_i.stdout.contains("99"));

        let sort_k = run_command("printf 'b 2\\na 10\\n' | sort -k 2 -n", Some(&cwd_str), None)
            .await
            .unwrap();
        assert_eq!(sort_k.stdout.lines().collect::<Vec<_>>(), vec!["b 2", "a 10"]);

        workspace_cache::global().unwatch_root(&base);
        let _ = fs::remove_dir_all(&base);
    }

    #[tokio::test]
    async fn batch_dag_after_and_fail_fast_work() {
        let jobs = vec![
            BatchJob {
                id: Some("step1".into()),
                cmd: "echo payload_42".into(),
                cwd: None,
                timeout_ms: None,
                after: vec![],
                after_any: vec![],
                reserve_output_bytes: None,
            },
            BatchJob {
                id: Some("step2".into()),
                cmd: "echo got_$OUT_step1".into(),
                cwd: None,
                timeout_ms: None,
                after: vec!["step1".into()],
                after_any: vec![],
                reserve_output_bytes: None,
            },
            BatchJob {
                id: Some("failer".into()),
                cmd: "false".into(),
                cwd: None,
                timeout_ms: None,
                after: vec![],
                after_any: vec![],
                reserve_output_bytes: None,
            },
            BatchJob {
                id: Some("skipped_dep".into()),
                cmd: "echo should_not_run".into(),
                cwd: None,
                timeout_ms: None,
                after: vec!["failer".into()],
                after_any: vec![],
                reserve_output_bytes: None,
            },
        ];
        let out = run_batch_with_opts(jobs, Some(4), None, false).await;
        assert_eq!(out.results[1].as_ref().unwrap().stdout.trim(), "got_payload_42");
        assert!(out.results[3]
            .as_ref()
            .unwrap_err()
            .contains("skipped: dependency 'failer' failed"));
    }

    #[tokio::test]
    async fn awk_supports_c_style_for_and_nested_if_aggregation() {
        let base = std::env::temp_dir().join(format!("fastsh_v2_awk_for_{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&base).unwrap();
        fs::write(
            base.join("req.log"),
            "ts=1 status=500 ip=10.0.0.2 path=/checkout\n\
             ts=2 status=200 ip=10.0.0.1 path=/health\n\
             ts=3 ip=10.0.0.1 status=500 path=/orders\n\
             ts=4 path=/checkout status=500 ip=10.0.0.2\n",
        )
        .unwrap();
        let cwd_str = base.to_string_lossy().into_owned();
        let res = run_command(
            "awk '/status=500/ { t++; for (i=1; i<=NF; i++) { if ($i ~ /^ip=/) ips[substr($i,4)]++; else if ($i ~ /^path=/) paths[substr($i,6)]++ } } END { print \"total:\", t; for (k in ips) print \"ip\", k, ips[k]; for (k in paths) print \"path\", k, paths[k] }' req.log",
            Some(&cwd_str),
            None,
        )
        .await
        .unwrap();
        assert_eq!(res.exit_code, 0, "stderr: {}", res.stderr);
        let lines: Vec<&str> = res.stdout.lines().collect();
        assert_eq!(
            lines,
            vec![
                "total: 3",
                "ip 10.0.0.1 1",
                "ip 10.0.0.2 2",
                "path /checkout 2",
                "path /orders 1",
            ]
        );

        let while_res = run_command(
            "awk 'BEGIN { i=0; while (i<5) { i++; if (i==2) continue; if (i==4) break; s+=i } print s }'",
            Some(&cwd_str),
            None,
        )
        .await
        .unwrap();
        assert_eq!(while_res.exit_code, 0);
        assert_eq!(while_res.stdout.trim(), "4");

        workspace_cache::global().unwatch_root(&base);
        let _ = fs::remove_dir_all(&base);
    }

    #[tokio::test]
    async fn rg_supports_dash_big_i_no_filename() {
        let base = std::env::temp_dir().join(format!("fastsh_v2_rgi_{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&base).unwrap();
        fs::write(base.join("a.log"), "status=500 ip=1.1.1.1\nstatus=200 ok\n").unwrap();
        fs::write(base.join("b.log"), "status=500 ip=2.2.2.2\n").unwrap();
        let cwd_str = base.to_string_lossy().into_owned();

        let res = run_command("rg -I -N 'status=500' a.log b.log", Some(&cwd_str), None)
            .await
            .unwrap();
        assert_eq!(res.exit_code, 0, "stderr: {}", res.stderr);
        let lines: Vec<&str> = res.stdout.lines().collect();
        assert_eq!(lines, vec!["status=500 ip=1.1.1.1", "status=500 ip=2.2.2.2"]);

        workspace_cache::global().unwatch_root(&base);
        let _ = fs::remove_dir_all(&base);
    }

    #[tokio::test]
    async fn rg_and_fd_case_mode_flags_last_flag_wins() {
        for flag in ["--case-sensitive", "-s"] {
            let cmd = format!("echo Needle | rg -i {flag} '^needle$'");
            let result = run_command(&cmd, None, None).await.unwrap();
            assert_eq!(result.exit_code, 1, "{cmd}: {}", result.stderr);
            assert!(result.stdout.is_empty(), "{cmd}: {}", result.stdout);

            let cmd = format!("echo Needle | rg {flag} -i '^needle$'");
            let result = run_command(&cmd, None, None).await.unwrap();
            assert_eq!(result.exit_code, 0, "{cmd}: {}", result.stderr);
            assert_eq!(result.stdout.trim_end(), "Needle", "{cmd}");
        }

        for flag in ["-S", "--smart-case"] {
            let cmd = format!("echo needle | rg -i {flag} '^Needle$'");
            let res = run_command(&cmd, None, None).await.unwrap();
            assert_eq!(res.exit_code, 1, "{cmd}: {}", res.stderr);
            assert!(res.stdout.is_empty(), "{cmd}: {}", res.stdout);

            let cmd = format!("echo needle | rg {flag} -i '^Needle$'");
            let res = run_command(&cmd, None, None).await.unwrap();
            assert_eq!(res.exit_code, 0, "{cmd}: {}", res.stderr);
            assert_eq!(res.stdout.trim_end(), "needle", "{cmd}");
        }

        let r_counts = run_command("echo needle | rg --counts -i -S -F -e 'Needle'", None, None)
            .await
            .unwrap();
        assert_eq!(r_counts.exit_code, 1, "stderr: {}", r_counts.stderr);
        assert_eq!(r_counts.stdout, "Needle\t0\n");

        let base = std::env::temp_dir().join(format!("fastsh_fd_case_{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(base.join("sub")).unwrap();
        fs::write(base.join("needle.txt"), "").unwrap();
        fs::write(base.join("sub").join("Needle.txt"), "").unwrap();
        let cwd = base.to_string_lossy().into_owned();

        for flag in ["-s", "--case-sensitive"] {
            let cmd = format!("fd -i {flag} 'Needle'");
            let res = run_command(&cmd, Some(&cwd), None).await.unwrap();
            assert_eq!(res.exit_code, 0, "{cmd}: {}", res.stderr);
            let lines: Vec<&str> = res.stdout.lines().collect();
            assert_eq!(lines.len(), 1, "{cmd}: {}", res.stdout);
            assert!(lines[0].ends_with("Needle.txt"), "{cmd}: {}", res.stdout);

            let cmd = format!("fd {flag} -i 'Needle'");
            let res = run_command(&cmd, Some(&cwd), None).await.unwrap();
            assert_eq!(res.exit_code, 0, "{cmd}: {}", res.stderr);
            assert!(
                res.stdout.contains("Needle.txt") && res.stdout.contains("needle.txt"),
                "{cmd}: {}",
                res.stdout
            );
        }

        workspace_cache::global().unwatch_root(&base);
        let _ = fs::remove_dir_all(&base);
    }

    #[tokio::test]
    async fn rg_distinguishes_read_errors_from_no_matches() {
        let base = std::env::temp_dir().join(format!("fastsh_rg_status_{}", std::process::id()));
        fs::create_dir_all(&base).unwrap();
        fs::write(base.join("match.txt"), "needle\n").unwrap();
        let cwd = base.to_string_lossy();

        for (cmd, code, has_match, has_error) in [
            ("rg needle match.txt", 0, true, false),
            ("rg absent match.txt", 1, false, false),
            ("rg needle missing.txt", 2, false, true),
            ("rg --files missing.txt", 2, false, true),
            ("rg needle missing.txt match.txt", 2, true, true),
            ("rg -q absent match.txt", 1, false, false),
            ("rg -q needle missing.txt", 2, false, true),
        ] {
            let result = run_command(cmd, Some(&cwd), None).await.unwrap();
            assert_eq!(result.exit_code, code, "{cmd}: {}", result.stderr);
            assert_eq!(result.stdout.contains("needle"), has_match, "{cmd}");
            assert_eq!(result.stderr.contains("missing.txt"), has_error, "{cmd}");
        }

        let quiet_match = run_command("rg -q needle missing.txt match.txt", Some(&cwd), None)
            .await
            .unwrap();
        assert_eq!(quiet_match.exit_code, 0);
        assert!(quiet_match.stdout.is_empty());

        let counts = run_command("rg --counts -F needle missing.txt match.txt", Some(&cwd), None)
            .await
            .unwrap();
        assert_eq!(counts.exit_code, 2);
        assert_eq!(counts.stdout, "needle\t1\n");
        assert!(counts.stderr.contains("missing.txt"));

        fs::remove_file(base.join("match.txt")).unwrap();
        fs::remove_dir(&base).unwrap();
    }

    #[tokio::test]
    async fn rg_reports_unreadable_files_by_name() {
        use std::os::windows::fs::OpenOptionsExt;

        let base = std::env::temp_dir().join(format!("fastsh_rg_locked_{}", std::process::id()));
        fs::create_dir_all(&base).unwrap();
        let path = base.join("locked.txt");
        fs::write(&path, "needle\n").unwrap();
        let locked = fs::OpenOptions::new()
            .read(true)
            .share_mode(0)
            .open(&path)
            .unwrap();

        let entries = [CachedFileEntry {
            abs_path: path.clone(),
            rel_path: "locked.txt".into(),
            file_name: "locked.txt".into(),
            ext_lower: "txt".into(),
            is_dir: false,
            is_file: true,
            is_symlink: false,
        }];
        let matcher = RegexMatcherBuilder::new().build("needle").unwrap();
        let ctx = ExecCtx {
            stats: Arc::new(ExecStats::default()),
            root: None,
            abort_event: None,
            allowed_read_files: Arc::new(Vec::new()),
        };
        for quiet in [false, true] {
            let (code, stdout, stderr) = search::search_cached_tree(
                true,
                &entries,
                &base,
                &matcher,
                &[],
                &[],
                false,
                false,
                quiet,
                false,
                false,
                true,
                true,
                false,
                EncodingMode::Auto,
                None,
                0,
                0,
                None,
                &ctx,
            )
            .unwrap();
            assert_eq!(code, 2, "quiet={quiet}: {stderr}");
            assert!(stdout.is_empty());
            assert!(stderr.contains("locked.txt"), "quiet={quiet}: {stderr}");
        }

        let cwd = base.to_string_lossy();
        let counts = run_command("rg --counts -F needle locked.txt", Some(&cwd), None)
            .await
            .unwrap();
        assert_eq!(counts.exit_code, 2);
        assert_eq!(counts.stdout, "needle\t0\n");
        assert!(counts.stderr.contains("rg: locked.txt:"), "{}", counts.stderr);

        drop(locked);
        fs::remove_file(path).unwrap();
        fs::remove_dir(&base).unwrap();
    }

    #[tokio::test]
    async fn root_fence_blocks_reads_redirects_pwd_uppercase_and_symlinks() {
        let base = std::env::temp_dir().join(format!("fastsh_root_hardening_{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        let inside = base.join("inside");
        let outside = base.join("outside");
        fs::create_dir_all(inside.join("sub")).unwrap();
        fs::create_dir_all(&outside).unwrap();

        let secret = outside.join("secret.txt");
        fs::write(&secret, "top_secret_token\n{\"k\":1}\n").unwrap();
        fs::write(inside.join("local.txt"), "hello\n").unwrap();
        let cwd_str = inside.to_string_lossy().into_owned();

        for cmd in [
            "cat ../outside/secret.txt",
            "head ../outside/secret.txt",
            "rg top_secret ../outside",
            "jq . ../outside/secret.txt",
            "awk '{print}' ../outside/secret.txt",
            "outline ../outside",
            "slice ../outside/secret.txt:1-2",
            "stat ../outside/secret.txt",
            "du ../outside",
            "realpath ../outside/secret.txt",
        ] {
            let r = run_command_with_root(cmd, Some(&cwd_str), None, Some(&inside))
                .await
                .unwrap();
            assert_ne!(r.exit_code, 0, "expected blocked read for `{cmd}`");
            assert!(
                r.stderr.contains("[blocked by --root"),
                "expected --root msg for `{cmd}`, got: {}",
                r.stderr
            );
        }

        for cmd in [
            "echo pwn > ../outside/pwn.txt",
            "cd .. && echo pwn > outside/pwn.txt",
            "cat < ../outside/secret.txt",
            "PWD=/c/Windows echo pwn",
            "export PWD=/c/Windows && echo pwn",
            "CAT ../outside/secret.txt",
            "RM ../outside/secret.txt",
        ] {
            let r = run_command_with_root(cmd, Some(&cwd_str), None, Some(&inside))
                .await
                .unwrap();
            assert_ne!(r.exit_code, 0, "expected blocked cmd `{cmd}`");
            assert!(
                r.stderr.contains("[blocked by --root"),
                "expected --root msg for `{cmd}`, got: {} (out: {})",
                r.stderr,
                r.stdout
            );
        }
        assert!(secret.is_file());
        assert!(!outside.join("pwn.txt").exists());

        #[cfg(windows)]
        {
            let link_path = inside.join("escape_link.txt");
            if std::os::windows::fs::symlink_file(&secret, &link_path).is_ok() {
                let r_read =
                    run_command_with_root("cat escape_link.txt", Some(&cwd_str), None, Some(&inside))
                        .await
                        .unwrap();
                assert_ne!(r_read.exit_code, 0);
                assert!(r_read.stderr.contains("[blocked by --root"));

                let r_tail = run_command_with_root(
                    "cat nonexistent/../escape_link.txt",
                    Some(&cwd_str),
                    None,
                    Some(&inside),
                )
                .await
                .unwrap();
                assert_ne!(r_tail.exit_code, 0);
                assert!(r_tail.stderr.contains("[blocked by --root"));

                let r_rm =
                    run_command_with_root("rm escape_link.txt", Some(&cwd_str), None, Some(&inside))
                        .await
                        .unwrap();
                assert_eq!(r_rm.exit_code, 0, "stderr: {}", r_rm.stderr);
                assert!(!link_path.exists());
                assert!(secret.is_file());
            }
        }

        workspace_cache::global().unwatch_root(&base);
        let _ = fs::remove_dir_all(&base);
    }

    #[tokio::test]
    async fn comprehensive_builtin_and_dag_regressions() {
        let base = std::env::temp_dir().join(format!("fastsh_v2_remed_reg_{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(base.join("sub")).unwrap();
        let cwd_str = base.to_string_lossy().into_owned();

        fs::write(base.join("ctx.txt"), "before\nhit_αβ\nafter\n").unwrap();
        let rg_c = run_command("rg -C 1 hit_ ctx.txt", Some(&cwd_str), None).await.unwrap();
        assert_eq!(rg_c.exit_code, 0);
        assert!(rg_c.stdout.contains("1-before"));
        assert!(rg_c.stdout.contains("2:hit_αβ"));
        assert!(rg_c.stdout.contains("3-after"));

        let rg_o = run_command("rg -o 'αβ' ctx.txt", Some(&cwd_str), None).await.unwrap();
        assert_eq!(rg_o.exit_code, 0);
        assert_eq!(rg_o.stdout.trim(), "2:αβ");

        let fd_0 = run_command("fd -t f -0 .", Some(&cwd_str), None).await.unwrap();
        assert_eq!(fd_0.exit_code, 0);
        assert!(fd_0.stdout.ends_with('\0'));

        fs::write(base.join("d1.txt"), "same\n").unwrap();
        fs::write(base.join("d2.txt"), "same\nextra\n").unwrap();
        let diff_res = run_command("diff -u d1.txt d2.txt", Some(&cwd_str), None).await.unwrap();
        assert_eq!(diff_res.exit_code, 1);
        assert!(diff_res.stdout.contains("+extra"));

        fs::write(base.join("utf.txt"), "héllo world\n").unwrap();
        let sed_i = run_command(
            "sed -i.bak 's/héllo/hi/' utf.txt && cat utf.txt && cat utf.txt.bak",
            Some(&cwd_str),
            None,
        )
        .await
        .unwrap();
        assert_eq!(sed_i.exit_code, 0);
        assert!(sed_i.stdout.contains("hi world"));
        assert!(sed_i.stdout.contains("héllo world"));

        let bad_dag = vec![BatchJob {
            id: Some("bad-id".into()),
            cmd: "echo hi".into(),
            cwd: None,
            timeout_ms: None,
            after: vec![],
            after_any: vec![],
            reserve_output_bytes: None,
        }];
        let bad_out = run_batch_with_opts(bad_dag, None, None, false).await;
        assert!(bad_out.results[0].is_err());

        let dup_dag = vec![
            BatchJob {
                id: Some("Foo".into()),
                cmd: "echo 1".into(),
                cwd: None,
                timeout_ms: None,
                after: vec![],
                after_any: vec![],
                reserve_output_bytes: None,
            },
            BatchJob {
                id: Some("foo".into()),
                cmd: "echo 2".into(),
                cwd: None,
                timeout_ms: None,
                after: vec![],
                after_any: vec![],
                reserve_output_bytes: None,
            },
        ];
        let dup_out = run_batch_with_opts(dup_dag, None, None, false).await;
        assert!(dup_out.results[0].is_err());

        let fail_fast_dag = vec![
            BatchJob {
                id: Some("bad".into()),
                cmd: "false".into(),
                cwd: None,
                timeout_ms: None,
                after: vec![],
                after_any: vec![],
                reserve_output_bytes: None,
            },
            BatchJob {
                id: Some("cleanup".into()),
                cmd: "echo cleaned_up".into(),
                cwd: None,
                timeout_ms: None,
                after: vec![],
                after_any: vec!["bad".into()],
                reserve_output_bytes: None,
            },
        ];
        let ff_out = run_batch_with_opts(fail_fast_dag, Some(2), None, true).await;
        assert_eq!(ff_out.results[1].as_ref().unwrap().stdout.trim(), "cleaned_up");

        let awk_multi = run_command(
            "printf 'a 1\nb 2\n' | awk '{\n  c[$1] += $2\n}\nEND {\n  delete c[\"a\"]\n  for (k in c) print k, c[k]\n}'",
            Some(&cwd_str),
            None,
        )
        .await
        .unwrap();
        assert_eq!(awk_multi.exit_code, 0, "stderr: {}", awk_multi.stderr);
        assert_eq!(awk_multi.stdout.trim(), "b 2");

        let awk_end = run_command("awk 'END { print NR }' d2.txt", Some(&cwd_str), None)
            .await
            .unwrap();
        assert_eq!(awk_end.stdout.trim(), "2");

        let awk_exit = run_command("awk 'BEGIN { exit 3 } END { print \"end_ran\" }'", Some(&cwd_str), None)
            .await
            .unwrap();
        assert_eq!(awk_exit.exit_code, 3);
        assert_eq!(awk_exit.stdout.trim(), "end_ran");

        let awk_field_gsub = run_command(
            "printf 'foo bar\n' | awk '{ $1 = \"X\"; gsub(/bar/, \"[&]\"); printf \"%s:%s\\n\", $0, \"p\\\\nq\" }'",
            Some(&cwd_str),
            None,
        )
        .await
        .unwrap();
        assert_eq!(awk_field_gsub.exit_code, 0, "stderr: {}", awk_field_gsub.stderr);
        assert_eq!(awk_field_gsub.stdout.trim(), r"X [bar]:p\nq");

        let fold_res = run_command("printf 'one two three\n' | fold -s -w 7", Some(&cwd_str), None)
            .await
            .unwrap();
        assert_eq!(
            fold_res.stdout.lines().collect::<Vec<_>>(),
            vec!["one ", "two ", "three"]
        );

        let compact_res = run_command(
            "printf '   Compiling a v0.1.0\n   Compiling b v0.1.0\n   Compiling c v0.1.0\n   Compiling d v0.1.0\n   Compiling e v0.1.0\n' | compact",
            Some(&cwd_str),
            None,
        )
        .await
        .unwrap();
        assert!(compact_res.stdout.contains("folded 5 build/compile"));

        let xargs_fifo = run_command("printf '1 2 3 4\n' | xargs -P 2 -n 1 echo", Some(&cwd_str), None)
            .await
            .unwrap();
        assert_eq!(
            xargs_fifo.stdout.lines().collect::<Vec<_>>(),
            vec!["1", "2", "3", "4"]
        );

        let xargs_r = run_command("printf '' | xargs -r echo nope", Some(&cwd_str), None)
            .await
            .unwrap();
        assert_eq!(xargs_r.exit_code, 0);
        assert!(xargs_r.stdout.is_empty());

        let xargs_i = run_command("printf 'a b\nc d\n' | xargs -I{} echo [{}]", Some(&cwd_str), None)
            .await
            .unwrap();
        assert_eq!(
            xargs_i.stdout.lines().collect::<Vec<_>>(),
            vec!["[a b]", "[c d]"]
        );

        let du_file = run_command("du -d 1 d2.txt", Some(&cwd_str), None).await.unwrap();
        assert_eq!(du_file.exit_code, 0);
        assert!(du_file.stdout.contains("d2.txt"));

        let touch_res = run_command("touch d1.txt && cat d1.txt", Some(&cwd_str), None)
            .await
            .unwrap();
        assert_eq!(touch_res.exit_code, 0);
        assert_eq!(touch_res.stdout.trim(), "same");

        let touch_missing_parent = run_command("touch missing_dir/file.txt", Some(&cwd_str), None)
            .await
            .unwrap();
        assert_ne!(touch_missing_parent.exit_code, 0);

        let env_res = run_command("env DROPME=1 env -u DROPME KEEP=42 env", Some(&cwd_str), None)
            .await
            .unwrap();
        assert_eq!(env_res.exit_code, 0);
        assert!(!env_res.stdout.contains("DROPME="));
        assert!(env_res.stdout.contains("KEEP=42"));

        workspace_cache::global().unwatch_root(&base);
        let _ = fs::remove_dir_all(&base);
    }

    #[tokio::test]
    async fn fetch_cli_flags_pipes_root_fence_and_sourceref_work() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let mut big_doc = String::from("# Loopback Paper\n\n## Intro\nLine 4 intro.\n\n");
        for i in 1..=260 {
            big_doc.push_str(&format!(
                "Line {i}: Detailed analysis of ReAdDirectoryChangesW and max_output_bytes in section {i} with padding text so doc clears 30KB easily.\n"
            ));
        }
        let body_arc = Arc::new(big_doc);
        assert!(body_arc.len() > 30_000);

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let body_srv = body_arc.clone();
        let srv = tokio::spawn(async move {
            for _ in 0..8 {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                let body = body_srv.clone();
                tokio::spawn(async move {
                    let mut buf = [0u8; 2048];
                    let _ = sock.read(&mut buf).await;
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/markdown; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        body.len(),
                        body
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                });
            }
        });

        let root_dir = std::env::temp_dir().join(format!("fastsh-fetch-root-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root_dir);
        fs::create_dir_all(&root_dir).unwrap();
        let root_str = root_dir.to_string_lossy().to_string();
        let url = format!("http://127.0.0.1:{}/doc?test={}", addr.port(), std::process::id());

        let bad_q = run_command(&format!("fetch {url} -q foo"), Some(&root_str), None)
            .await
            .unwrap();
        assert_eq!(bad_q.exit_code, 2);
        assert!(bad_q.stderr.contains("unsupported flag '-q'"));

        let bad_lines = run_command(&format!("fetch {url} --lines 80-42"), Some(&root_str), None)
            .await
            .unwrap();
        assert_eq!(bad_lines.exit_code, 2);

        let full = run_command_with_root(
            &format!("fetch {url} --fresh"),
            Some(&root_str),
            None,
            Some(&root_dir),
        )
        .await
        .unwrap();
        assert_eq!(full.exit_code, 0, "stderr: {}", full.stderr);
        assert!(full.stdout.len() > 30_000, "unexpected chop: {}", full.stdout.len());
        assert!(full.stdout.contains("Line 260:"));
        let sr = full
            .source_ref
            .as_ref()
            .expect("unpiped single fetch must attach SourceRef");
        let cache_txt = sr.cache_path.clone();

        let piped = run_command_with_root(
            &format!("fetch {url} | wc -l"),
            Some(&root_str),
            None,
            Some(&root_dir),
        )
        .await
        .unwrap();
        assert_eq!(piped.exit_code, 0, "stderr: {}", piped.stderr);
        assert!(piped.source_ref.is_none());
        let wc_lines: usize = piped.stdout.trim().parse().unwrap();
        assert!(wc_lines >= 260, "expected >= 260 lines, got {wc_lines}");

        let sliced = run_command_with_root(
            &format!("fetch {url} --lines 42-80"),
            Some(&root_str),
            None,
            Some(&root_dir),
        )
        .await
        .unwrap();
        assert_eq!(sliced.exit_code, 0, "stderr: {}", sliced.stderr);
        assert!(sliced.stdout.contains("showing lines 42-80"));

        let queried = run_command_with_root(
            &format!("fetch {url} --query \"max_output_bytes section 10\""),
            Some(&root_str),
            None,
            Some(&root_dir),
        )
        .await
        .unwrap();
        assert_eq!(queried.exit_code, 0, "stderr: {}", queried.stderr);
        assert!(queried.stdout.contains("max_output_bytes"));

        let blocked = run_command_with_root(
            &format!("fetch {url} -o ../escaped.md"),
            Some(&root_str),
            None,
            Some(&root_dir),
        )
        .await
        .unwrap();
        assert_eq!(blocked.exit_code, 1);
        assert!(blocked.stderr.contains("[blocked by --root"));

        srv.abort();
        if let Some(p) = cache_txt {
            let _ = fs::remove_file(&p);
            if let Some(stem) = p.file_stem().and_then(|s| s.to_str()) {
                let _ = fs::remove_file(p.with_file_name(format!("{stem}.meta.json")));
            }
        }
        let _ = fs::remove_dir_all(&root_dir);
    }

    #[tokio::test]
    async fn fetch_out_dot_under_root_fails_safely_without_tmp_files() {
        let root_dir =
            std::env::temp_dir().join(format!("fastsh-fetch-dot-root-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root_dir);
        let sub_dir = root_dir.join("sub");
        fs::create_dir_all(&sub_dir).unwrap();
        let root_str = root_dir.to_string_lossy().to_string();
        let sub_str = sub_dir.to_string_lossy().to_string();
        let url = "http://127.0.0.1:1/never-reached";

        let res_root = run_command_with_root(
            &format!("fetch {url} -o ."),
            Some(&root_str),
            None,
            Some(&root_dir),
        )
        .await
        .unwrap();
        assert_ne!(res_root.exit_code, 0);

        let res_sub = run_command_with_root(
            &format!("fetch {url} -o ."),
            Some(&sub_str),
            None,
            Some(&root_dir),
        )
        .await
        .unwrap();
        assert_ne!(res_sub.exit_code, 0);

        let res_env_sub = run_command_with_root(
            &format!("env FOO=1 fetch {url} -o ."),
            Some(&sub_str),
            None,
            Some(&root_dir),
        )
        .await
        .unwrap();
        assert_ne!(res_env_sub.exit_code, 0);

        for dir in [&root_dir, &sub_dir] {
            for entry in fs::read_dir(dir).unwrap() {
                let name = entry.unwrap().file_name().to_string_lossy().into_owned();
                assert!(
                    !name.contains(".tmp."),
                    "unexpected temp file '{name}' in {}",
                    dir.display()
                );
            }
        }

        let _ = fs::remove_dir_all(&root_dir);
    }

    #[tokio::test]
    async fn rm_empty_dir_preprocess_sort_k_rg_smart_case_and_dag_file_under_root() {
        let base = std::env::temp_dir().join(format!("fastsh_issue6_suite_{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(base.join("empty_d")).unwrap();
        fs::create_dir_all(base.join("keep_d")).unwrap();
        fs::write(base.join("data.txt"), "b 10\na 2\nc 20\n").unwrap();
        fs::write(base.join("src_text.txt"), "foo\nFoo\nBAR\n").unwrap();
        fs::write(base.join(".gitignore"), "ignored.log\n").unwrap();
        fs::write(base.join("ignored.log"), "secret\n").unwrap();
        let cwd = base.to_string_lossy().into_owned();

        let rm_err = run_command("rm empty_d", Some(&cwd), None).await.unwrap();
        assert_ne!(rm_err.exit_code, 0);
        assert!(rm_err.stderr.to_ascii_lowercase().contains("is a directory"));
        assert!(base.join("empty_d").is_dir());

        let rm_d = run_command("rm -d keep_d", Some(&cwd), None).await.unwrap();
        assert_eq!(rm_d.exit_code, 0, "stderr: {}", rm_d.stderr);
        assert!(!base.join("keep_d").exists());

        assert_eq!(preprocess_command(r#"sed "/a/d" file.txt"#), r#"sed "/a/d" file.txt"#);
        assert_eq!(
            preprocess_command(r#"awk "/a/ {print}" file.txt"#),
            r#"awk "/a/ {print}" file.txt"#
        );
        assert_eq!(
            preprocess_command(r#"echo "foo\\" > /dev/null"#),
            r#"echo "foo\\" > NUL"#
        );
        assert_eq!(
            preprocess_command(r#"echo "foo\\"; ls /f/bar"#),
            r#"echo "foo\\"; ls F:/bar"#
        );
        let sed_out = run_command(r#"sed "/a/d" data.txt"#, Some(&cwd), None)
            .await
            .unwrap();
        assert_eq!(sed_out.exit_code, 0, "stderr: {}", sed_out.stderr);
        assert_eq!(sed_out.stdout.replace("\r\n", "\n"), "b 10\nc 20\n");

        let s_asc = run_command("sort -k 2n data.txt", Some(&cwd), None).await.unwrap();
        assert_eq!(s_asc.exit_code, 0);
        assert_eq!(s_asc.stdout.replace("\r\n", "\n"), "a 2\nb 10\nc 20\n");
        let s_desc = run_command("sort -k 2,2nr data.txt", Some(&cwd), None).await.unwrap();
        assert_eq!(s_desc.stdout.replace("\r\n", "\n"), "c 20\nb 10\na 2\n");

        let fd_res = run_command("fd", Some(&cwd), None).await.unwrap();
        assert!(
            fd_res.hint.as_deref().unwrap_or("").contains("-HI"),
            "fd hint: {:?}",
            fd_res.hint
        );
        let rg_files = run_command("rg --files", Some(&cwd), None).await.unwrap();
        assert!(
            rg_files.hint.as_deref().unwrap_or("").contains("--hidden --no-ignore"),
            "hint: {:?}",
            rg_files.hint
        );
        let rg_cnt_lc = run_command("rg --counts -F -S -e foo src_text.txt", Some(&cwd), None)
            .await
            .unwrap();
        assert!(rg_cnt_lc.stdout.contains("foo\t2"), "out: {}", rg_cnt_lc.stdout);
        let rg_cnt_mix =
            run_command("rg --counts -F -S -e foo -e BAR src_text.txt", Some(&cwd), None)
                .await
                .unwrap();
        assert!(rg_cnt_mix.stdout.contains("foo\t2"), "out: {}", rg_cnt_mix.stdout);
        assert!(rg_cnt_mix.stdout.contains("BAR\t1"), "out: {}", rg_cnt_mix.stdout);

        let jobs = vec![
            BatchJob {
                id: Some("a".into()),
                cmd: "echo tiny_payload".into(),
                cwd: Some(cwd.clone()),
                timeout_ms: None,
                after: vec![],
                after_any: vec![],
                reserve_output_bytes: None,
            },
            BatchJob {
                id: Some("b".into()),
                cmd: r#"echo PATH="$FILE_a"; cat "$FILE_a""#.into(),
                cwd: Some(cwd.clone()),
                timeout_ms: None,
                after: vec!["a".into()],
                after_any: vec![],
                reserve_output_bytes: None,
            },
        ];
        let batch_res = run_batch_with_root(jobs, Some(2), Some(&base)).await;
        let b_out = batch_res.results[1].as_ref().unwrap();
        assert_eq!(b_out.exit_code, 0, "stderr: {}", b_out.stderr);
        assert!(b_out.stdout.contains("tiny_payload"), "stdout: {}", b_out.stdout);
        let file_line = b_out.stdout.lines().find(|l| l.starts_with("PATH=")).unwrap();
        let leaked_path = PathBuf::from(&file_line["PATH=".len()..]);
        assert!(
            !leaked_path.exists(),
            "batch temp file {} should have been cleaned up",
            leaked_path.display()
        );

        let _ = fs::remove_dir_all(&base);
    }

    #[tokio::test]
    async fn search_line_anchors_match_every_line_lf_and_crlf() {
        let base = std::env::temp_dir().join(format!("fastsh_anchor_{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&base).unwrap();
        fs::write(base.join("lf.txt"), "x total\nkeep\n").unwrap();
        fs::write(base.join("crlf.txt"), "x total\r\nkeep\r\n").unwrap();
        let cwd = base.to_string_lossy().into_owned();
        for file in ["lf.txt", "crlf.txt"] {
            for (cmd, want) in [
                ("grep 'total$'", "x total"),
                ("grep -v ' total$'", "keep"),
                ("grep '^keep'", "keep"),
                ("rg -N 'total$'", "x total"),
                ("cat FILE | grep -v ' total$'", "keep"),
            ] {
                let full_cmd = if cmd.contains("FILE") {
                    cmd.replace("FILE", file)
                } else {
                    format!("{cmd} {file}")
                };
                let out = run_command(&full_cmd, Some(&cwd), None).await.unwrap();
                assert_eq!(out.exit_code, 0, "{full_cmd}: {}", out.stderr);
                assert_eq!(out.stdout.trim_end(), want, "{full_cmd}: {}", out.stderr);
            }
        }
        let _ = fs::remove_dir_all(&base);
    }

    #[tokio::test]
    async fn lowercase_shell_vars_and_unset_work_on_windows() {
        for (cmd, want) in [
            ("d=build; echo rm -rf $d/x", "rm -rf build/x"),
            ("x=$(echo hi); echo $x", "hi"),
            ("a=1 && b=$a || b=2; echo $b", "1"),
            ("(n=sub; echo $n)", "sub"),
            ("v=1; unset v; echo [$v]", "[]"),
            ("v=1; unset -v v; echo [$v]", "[]"),
            ("k=v; v=1; unset $k; echo [$v]", "[]"),
            ("v=1; UNSET v; echo [$v]", "[]"),
            ("v=1; echo $(unset v; echo [$v])", "[]"),
        ] {
            let out = run_command(cmd, None, None).await.unwrap();
            assert_eq!(out.exit_code, 0, "{cmd}: {}", out.stderr);
            assert_eq!(out.stdout.trim_end(), want, "{cmd}: {}", out.stderr);
        }

        for cmd in ["path=src; echo $path", "pwd=C:/Windows; pwd"] {
            let out = run_command(cmd, None, None).await.unwrap();
            assert_eq!(out.exit_code, 1, "{cmd}: {}", out.stdout);
            assert!(out.stderr.contains("collides with"), "{cmd}: {}", out.stderr);
        }

        let sub = run_command("echo $(q=1; echo $q)", None, None).await.unwrap();
        assert_eq!(sub.exit_code, 0, "stderr={}", sub.stderr);
        assert_eq!(sub.stdout.trim(), "1");

        let batch = run_batch(
            vec![
                BatchJob {
                    id: Some("a".into()),
                    cmd: "echo ok".into(),
                    cwd: None,
                    timeout_ms: None,
                    after: vec![],
                    after_any: vec![],
                    reserve_output_bytes: None,
                },
                BatchJob {
                    id: Some("b".into()),
                    cmd: "out_a=bad; echo $out_a".into(),
                    cwd: None,
                    timeout_ms: None,
                    after: vec!["a".into()],
                    after_any: vec![],
                    reserve_output_bytes: None,
                },
            ],
            Some(2),
        )
        .await;
        let b_res = batch.results[1].as_ref().unwrap();
        assert_eq!(b_res.exit_code, 1);
        assert!(b_res.stderr.contains("collides with"), "{}", b_res.stderr);
    }

    #[tokio::test]
    async fn rg_text_flag_searches_binary_files_and_reports_explicit_binary() {
        let base = std::env::temp_dir().join(format!("fastsh_rg_text_{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&base).unwrap();
        fs::write(base.join("bin.dat"), b"header\x00\x01\nneedle_match\x00tail\n").unwrap();
        let cwd_str = base.to_string_lossy().into_owned();

        let r_explicit = run_command("rg needle_match bin.dat", Some(&cwd_str), None)
            .await
            .unwrap();
        assert_eq!(r_explicit.exit_code, 0, "stderr: {}", r_explicit.stderr);
        assert!(
            r_explicit.stdout.contains("binary file matches"),
            "stdout: {}",
            r_explicit.stdout
        );
        assert!(!r_explicit.stdout.contains('\0'));

        let r_dir_skip = run_command("rg needle_match .", Some(&cwd_str), None)
            .await
            .unwrap();
        assert_eq!(r_dir_skip.exit_code, 1, "stdout: {}", r_dir_skip.stdout);
        assert!(r_dir_skip.stdout.is_empty());

        for cmd in [
            "rg -a needle_match bin.dat",
            "rg --text needle_match bin.dat",
            "rg -a needle_match .",
        ] {
            let r = run_command(cmd, Some(&cwd_str), None).await.unwrap();
            assert_eq!(r.exit_code, 0, "{cmd} stderr: {}", r.stderr);
            assert!(r.stdout.contains("needle_match"), "{cmd} stdout: {}", r.stdout);
        }

        let r_warm_text = run_command("rg -a needle_match .", Some(&cwd_str), None)
            .await
            .unwrap();
        assert_eq!(r_warm_text.exit_code, 0);
        assert!(r_warm_text.stdout.contains("needle_match"));

        let r_warm_skip = run_command("rg needle_match .", Some(&cwd_str), None)
            .await
            .unwrap();
        assert_eq!(r_warm_skip.exit_code, 1);

        let r_cnt = run_command("rg -a -c needle_match bin.dat", Some(&cwd_str), None)
            .await
            .unwrap();
        assert_eq!(r_cnt.exit_code, 0);
        assert_eq!(r_cnt.stdout, "1\n");

        let r_files = run_command("rg -a -l needle_match .", Some(&cwd_str), None)
            .await
            .unwrap();
        assert_eq!(r_files.exit_code, 0);
        assert!(r_files.stdout.contains("bin.dat"), "stdout: {}", r_files.stdout);

        let r_counts = run_command("rg --counts -a -F -e needle_match .", Some(&cwd_str), None)
            .await
            .unwrap();
        assert_eq!(r_counts.exit_code, 0, "stderr: {}", r_counts.stderr);
        assert_eq!(r_counts.stdout, "needle_match\t1\n");

        workspace_cache::global().unwatch_root(&base);
        let _ = fs::remove_dir_all(&base);
    }

    #[tokio::test]
    async fn outline_does_not_poison_workspace_cache_noise_dirs() {
        let base = std::env::temp_dir().join(format!("fastsh_outline_cache_{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(base.join("src")).unwrap();
        fs::create_dir_all(base.join("node_modules").join("pkg")).unwrap();
        fs::write(base.join("src").join("lib.rs"), "pub fn clean_symbol() {}\n").unwrap();
        fs::write(
            base.join("node_modules").join("pkg").join("index.js"),
            "function noisySymbol() {}\n",
        )
        .unwrap();
        let cwd_str = base.to_string_lossy().into_owned();

        let out_res = run_command("outline .", Some(&cwd_str), None).await.unwrap();
        assert_eq!(out_res.exit_code, 0, "stderr: {}", out_res.stderr);
        assert!(out_res.stdout.contains("clean_symbol"), "{}", out_res.stdout);
        assert!(!out_res.stdout.contains("node_modules"), "{}", out_res.stdout);

        let fd_res = run_command("fd -t f .", Some(&cwd_str), None).await.unwrap();
        assert_eq!(fd_res.exit_code, 0, "stderr: {}", fd_res.stderr);
        assert!(fd_res.stdout.contains("lib.rs"), "{}", fd_res.stdout);
        assert!(!fd_res.stdout.contains("node_modules"), "{}", fd_res.stdout);

        workspace_cache::global().unwatch_root(&base);
        let _ = fs::remove_dir_all(&base);
    }

    #[tokio::test]
    async fn rg_encoding_flag_and_iconv_builtin_handle_cp932_and_gbk() {
        let base = std::env::temp_dir().join(format!("fastsh_encoding_test_{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&base).unwrap();

        let jp_text = "こんにちは世界\n確定申告テスト\n行3\n";
        let (sjis_cow, _, _) = encoding_rs::SHIFT_JIS.encode(jp_text);
        let sjis_path = base.join("jp_sjis.csv");
        fs::write(&sjis_path, sjis_cow.as_ref()).unwrap();

        let zh_text = "中文编码测试\n关键词命中\n";
        let (gbk_cow, _, _) = encoding_rs::GBK.encode(zh_text);
        let gbk_path = base.join("zh_gbk.txt");
        fs::write(&gbk_path, gbk_cow.as_ref()).unwrap();

        let utf8_path = base.join("utf8.txt");
        fs::write(&utf8_path, "alpha\nbeta\nfoo123bar\n").unwrap();

        let cwd_str = base.to_string_lossy().into_owned();

        let r_file = run_command("rg -E cp932 '確定申告' jp_sjis.csv", Some(&cwd_str), None)
            .await
            .unwrap();
        assert_eq!(r_file.exit_code, 0, "stderr: {}", r_file.stderr);
        assert!(r_file.stdout.contains("確定申告テスト"), "stdout: {}", r_file.stdout);

        let r_walk = run_command("rg --encoding=shift_jis '確定申告' .", Some(&cwd_str), None)
            .await
            .unwrap();
        assert_eq!(r_walk.exit_code, 0, "stderr: {}", r_walk.stderr);
        assert!(r_walk.stdout.contains("jp_sjis.csv"), "stdout: {}", r_walk.stdout);

        let r_warm = run_command("rg -E sjis '確定申告' .", Some(&cwd_str), None)
            .await
            .unwrap();
        assert_eq!(r_warm.exit_code, 0, "stderr: {}", r_warm.stderr);
        assert!(r_warm.stdout.contains("確定申告テスト"), "stdout: {}", r_warm.stdout);

        let r_gbk = run_command("rg -E gbk '关键词命中' .", Some(&cwd_str), None)
            .await
            .unwrap();
        assert_eq!(r_gbk.exit_code, 0, "stderr: {}", r_gbk.stderr);
        assert!(r_gbk.stdout.contains("zh_gbk.txt"), "stdout: {}", r_gbk.stdout);

        let r_counts = run_command("rg --counts -E cp932 -F -e '確定申告' .", Some(&cwd_str), None)
            .await
            .unwrap();
        assert_eq!(r_counts.exit_code, 0, "stderr: {}", r_counts.stderr);
        assert_eq!(r_counts.stdout, "確定申告\t1\n");

        let r_grep = run_command("grep -E 'foo[0-9]+bar' utf8.txt", Some(&cwd_str), None)
            .await
            .unwrap();
        assert_eq!(r_grep.exit_code, 0, "stderr: {}", r_grep.stderr);
        assert!(r_grep.stdout.contains("foo123bar"), "stdout: {}", r_grep.stdout);

        let r_iconv = run_command(
            "iconv -f cp932 -t utf-8 jp_sjis.csv | rg '確定申告'",
            Some(&cwd_str),
            None,
        )
        .await
        .unwrap();
        assert_eq!(r_iconv.exit_code, 0, "stderr: {}", r_iconv.stderr);
        assert!(r_iconv.stdout.contains("確定申告テスト"), "stdout: {}", r_iconv.stdout);

        let r_roundtrip = run_command(
            "iconv -f cp932 -t utf-8 jp_sjis.csv | iconv -f utf-8 -t cp932 -o out_sjis.csv",
            Some(&cwd_str),
            None,
        )
        .await
        .unwrap();
        assert_eq!(r_roundtrip.exit_code, 0, "stderr: {}", r_roundtrip.stderr);
        assert_eq!(fs::read(base.join("out_sjis.csv")).unwrap(), sjis_cow.as_ref());

        let r_blocked = run_command_with_root(
            "iconv -f cp932 -t utf-8 jp_sjis.csv -o ../escaped.txt",
            Some(&cwd_str),
            None,
            Some(&base),
        )
        .await
        .unwrap();
        assert_ne!(r_blocked.exit_code, 0);
        assert!(
            r_blocked.stderr.contains("blocked by --root"),
            "stderr: {}",
            r_blocked.stderr
        );

        workspace_cache::global().unwatch_root(&base);
        let _ = fs::remove_dir_all(&base);
    }

    #[tokio::test]
    async fn rg_inline_fallback_encoding_env_and_utf16_bom_counts() {
        let base = std::env::temp_dir().join(format!(
            "fastsh_inline_enc_test_{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&base).unwrap();

        let (sjis_cow, _, _) = encoding_rs::SHIFT_JIS.encode("確定申告ライン\n");
        fs::write(base.join("jp_sjis.csv"), sjis_cow.as_ref()).unwrap();
        fs::write(base.join("utf8.txt"), "utf8_needle\n").unwrap();

        let mut u16_bom = vec![0xFF, 0xFE];
        for unit in "テストUTF16行\n".encode_utf16() {
            u16_bom.extend_from_slice(&unit.to_le_bytes());
        }
        fs::write(base.join("u16le.txt"), &u16_bom).unwrap();

        let mut big_bin = vec![0x89u8, 0x50, 0x4E, 0x47, 0x00, 0x0A];
        big_bin.resize(600 * 1024, 0xFF);
        big_bin.extend_from_slice(sjis_cow.as_ref());
        fs::write(base.join("big_bin.dat"), &big_bin).unwrap();

        let cwd_str = base.to_string_lossy().into_owned();

        let r_inline = run_command(
            "FASTSH_FALLBACK_ENCODING=cp932 rg '確定申告' .",
            Some(&cwd_str),
            None,
        )
        .await
        .unwrap();
        assert_eq!(r_inline.exit_code, 0, "stderr: {}", r_inline.stderr);
        assert!(r_inline.stdout.contains("jp_sjis.csv"), "stdout: {}", r_inline.stdout);
        assert!(!r_inline.stdout.contains("big_bin.dat"), "stdout: {}", r_inline.stdout);

        let r_utf8 = run_command(
            "FASTSH_FALLBACK_ENCODING=cp932 rg 'utf8_needle' .",
            Some(&cwd_str),
            None,
        )
        .await
        .unwrap();
        assert_eq!(r_utf8.exit_code, 0, "stderr: {}", r_utf8.stderr);
        assert!(r_utf8.stdout.contains("utf8.txt"), "stdout: {}", r_utf8.stdout);

        let r_u16 = run_command("rg 'テストUTF16行' .", Some(&cwd_str), None)
            .await
            .unwrap();
        assert_eq!(r_u16.exit_code, 0, "stderr: {}", r_u16.stderr);
        assert!(r_u16.stdout.contains("u16le.txt"), "stdout: {}", r_u16.stdout);

        let r_counts_auto = run_command("rg --counts -F -e 'テストUTF16行' .", Some(&cwd_str), None)
            .await
            .unwrap();
        assert_eq!(r_counts_auto.stdout, "テストUTF16行\t1\n");

        let r_counts_fb = run_command(
            "FASTSH_FALLBACK_ENCODING=utf-16le rg --counts -F -e 'テストUTF16行' .",
            Some(&cwd_str),
            None,
        )
        .await
        .unwrap();
        assert_eq!(r_counts_fb.stdout, "テストUTF16行\t1\n");

        let r_none = run_command("rg -E none 'テストUTF16行' u16le.txt", Some(&cwd_str), None)
            .await
            .unwrap();
        assert_eq!(r_none.exit_code, 1);

        let r_inplace = run_command(
            "iconv -f cp932 -t utf-8 jp_sjis.csv -o jp_sjis.csv",
            Some(&cwd_str),
            None,
        )
        .await
        .unwrap();
        assert_eq!(r_inplace.exit_code, 0, "stderr: {}", r_inplace.stderr);
        let r_after = run_command("rg '確定申告' jp_sjis.csv", Some(&cwd_str), None)
            .await
            .unwrap();
        assert_eq!(r_after.exit_code, 0, "stderr: {}", r_after.stderr);
        assert!(r_after.stdout.contains("確定申告ライン"), "stdout: {}", r_after.stdout);

        workspace_cache::global().unwatch_root(&base);
        let _ = fs::remove_dir_all(&base);
    }

    #[tokio::test]
    async fn root_fence_blocks_sim_cwd_desyncs_export_test_globs_and_cp_junction() {
        let base = std::env::temp_dir().join(format!("fastsh_root_desync_junc_{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        let root = base.join("root");
        let outside = base.join("outside");
        fs::create_dir_all(root.join("sub")).unwrap();
        fs::create_dir_all(outside.join("secret_dir")).unwrap();
        fs::write(root.join("local.txt"), "ok\n").unwrap();
        fs::write(root.join("sub").join("inside.txt"), "inside\n").unwrap();
        fs::write(outside.join("secret_dir").join("secret.txt"), "secret\n").unwrap();
        let root_str = root.to_string_lossy().into_owned();

        for cmd in [
            "cd sub/nonexistent; echo pwn > ../../outside/pwn.txt",
            "cd nope && echo pwn > ../outside/pwn.txt",
            "false && cd sub; echo pwn > ../outside/pwn.txt",
            "true || cd sub; echo pwn > ../outside/pwn.txt",
            "cd sub | echo hi; echo pwn > ../../outside/pwn.txt",
            "cd sub | cat > ../../outside/pwn.txt",
            "echo $(cd sub; pwd) > ../../outside/pwn.txt",
            "cd nope; echo $(true) > ../outside/pwn.txt",
            "V='PWD=../outside'; export $V && pwd",
            "V='PWD=../outside'; export $V; echo pwn > pwn.txt",
            "K='PWD=C:/Windows'; export $K && echo pwn > pwn.txt",
            "F='../outside/pwn.txt'; echo pwn > $F",
            "echo pwn > sub/*.txt",
            "echo ../*",
            "echo ../outside/*.txt",
            "echo {..,sub}/*.txt",
            "X=..; echo $X/*",
            "test -e ../outside/secret_dir/secret.txt",
            "[ -f ../outside/secret_dir/secret.txt ]",
            "[ ! -e ../outside/secret_dir/secret.txt ]",
            "test -d ../outside",
        ] {
            let r = run_command_with_root(cmd, Some(&root_str), None, Some(&root))
                .await
                .unwrap();
            assert_ne!(r.exit_code, 0, "expected non-zero for `{cmd}` (stdout={})", r.stdout);
            assert!(
                r.stderr.contains("[blocked by --root"),
                "expected --root block for `{cmd}`, got stderr=`{}` stdout=`{}`",
                r.stderr,
                r.stdout
            );
        }
        assert!(!outside.join("pwn.txt").exists());

        let ok_test = run_command_with_root(
            "test -f local.txt && [ -e sub/inside.txt ] && cd sub && echo ok > ok.txt",
            Some(&root_str),
            None,
            Some(&root),
        )
        .await
        .unwrap();
        assert_eq!(ok_test.exit_code, 0, "stderr: {}", ok_test.stderr);
        assert!(root.join("sub").join("ok.txt").is_file());

        #[cfg(windows)]
        {
            let src_dir = root.join("src_tree");
            fs::create_dir_all(&src_dir).unwrap();
            let junc_path = src_dir.join("escape_junc");
            let junc_out = std::process::Command::new("cmd")
                .args([
                    "/c",
                    "mklink",
                    "/J",
                    &junc_path.to_string_lossy(),
                    &outside.join("secret_dir").to_string_lossy(),
                ])
                .output();
            if junc_out.is_ok_and(|o| o.status.success()) {
                let cp_res = run_command_with_root(
                    "cp -r src_tree dst_tree",
                    Some(&root_str),
                    None,
                    Some(&root),
                )
                .await
                .unwrap();
                assert_ne!(cp_res.exit_code, 0, "cp -r must reject escaping junction");
                assert!(cp_res.stderr.contains("blocked by --root"), "stderr: {}", cp_res.stderr);
                assert!(!root.join("dst_tree").join("escape_junc").join("secret.txt").exists());

                let dst_junc = root.join("dst_junc");
                let _ = std::process::Command::new("cmd")
                    .args([
                        "/c",
                        "mklink",
                        "/J",
                        &dst_junc.to_string_lossy(),
                        &outside.join("secret_dir").to_string_lossy(),
                    ])
                    .output();
                let cp_dst = run_command_with_root(
                    "cp -r sub dst_junc",
                    Some(&root_str),
                    None,
                    Some(&root),
                )
                .await
                .unwrap();
                assert_ne!(cp_dst.exit_code, 0, "cp -r must reject escaping dst junction");
                assert!(!outside.join("secret_dir").join("inside.txt").exists());
                let _ = fs::remove_dir(&junc_path);
                let _ = fs::remove_dir(&dst_junc);
            }
        }

        workspace_cache::global().unwatch_root(&base);
        let _ = fs::remove_dir_all(&base);
    }

    #[tokio::test]
    async fn dynamic_cmd_routes_through_runner_win() {
        let r = run_command("X=cmd; $X /c echo dyn_win_ok", None, None)
            .await
            .unwrap();
        assert_eq!(r.exit_code, 0, "stderr: {}", r.stderr);
        assert!(r.used_external, "dynamic $cmd must route through ExternalWinCommand/runner_win");
        assert!(r.stdout.contains("dyn_win_ok"), "stdout: {}", r.stdout);
    }

    #[tokio::test]
    async fn timeout_and_cancel_abort_slow_builtins_promptly_without_deadlock() {
        let t0 = Instant::now();
        let timed = run_command("awk 'BEGIN { while (1) {} }'", None, Some(50))
            .await
            .unwrap();
        let elapsed = t0.elapsed();
        assert_eq!(timed.exit_code, 124, "stderr: {}", timed.stderr);
        assert!(timed.timed_out);
        assert!(elapsed < Duration::from_secs(2), "timed out took too long: {elapsed:?}");

        let cancel = CancelHandle::new();
        let cancel_trigger = cancel.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(40)).await;
            cancel_trigger.cancel();
        });
        let t1 = Instant::now();
        let cancelled = run_command_with_root_cancel(
            "awk 'BEGIN { while (1) {} }'",
            None,
            None,
            None,
            Some(cancel),
        )
        .await
        .unwrap();
        assert_eq!(cancelled.exit_code, 124, "stderr: {}", cancelled.stderr);
        assert!(t1.elapsed() < Duration::from_secs(2));
    }

    #[tokio::test]
    async fn direct_builtin_fast_path_runs_when_cancel_handle_is_supplied() {
        super::exec::reset_direct_builtin_hits();
        let r = run_command_with_root_cancel("echo ok", None, None, None, Some(CancelHandle::new()))
            .await
            .unwrap();
        assert_eq!(r.exit_code, 0, "stderr: {}", r.stderr);
        assert_eq!(r.stdout.trim(), "ok");
        assert_eq!(
            super::exec::direct_builtin_hits(),
            1,
            "Instant tier must use try_direct_builtin"
        );

        super::exec::reset_direct_builtin_hits();
        let r = run_command_with_root_cancel(
            "wc -l Cargo.toml",
            None,
            None,
            None,
            Some(CancelHandle::new()),
        )
        .await
        .unwrap();
        assert_eq!(r.exit_code, 0, "stderr: {}", r.stderr);
        assert!(!r.stdout.trim().is_empty());
        assert_eq!(
            super::exec::direct_builtin_hits(),
            1,
            "Fast tier must use try_direct_builtin"
        );
    }

    #[tokio::test]
    async fn pre_cancelled_direct_builtin_returns_124_without_timeout_flag() {
        for cmd in ["echo ok", "wc -l Cargo.toml"] {
            let cancel = CancelHandle::new();
            cancel.cancel();
            super::exec::reset_direct_builtin_hits();
            let r = run_command_with_root_cancel(cmd, None, None, None, Some(cancel))
                .await
                .unwrap();
            assert_eq!(r.exit_code, 124, "{cmd}");
            assert!(!r.timed_out, "{cmd}");
            assert!(r.stdout.is_empty(), "{cmd}: {}", r.stdout);
            assert!(r.stderr.is_empty(), "{cmd}: {}", r.stderr);
            assert!(r.used_builtin, "{cmd}");
            assert_eq!(super::exec::direct_builtin_hits(), 1, "{cmd}");
        }
    }

    #[tokio::test]
    async fn mid_flight_cancel_of_cooperative_fast_builtin_returns_124_not_timed_out() {
        let cancel = CancelHandle::new();
        let trigger = cancel.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(40)).await;
            trigger.cancel();
        });
        super::exec::reset_direct_builtin_hits();
        let t0 = Instant::now();
        let r = run_command_with_root_cancel(
            "awk 'BEGIN { while (1) {} }'",
            None,
            None,
            None,
            Some(cancel),
        )
        .await
        .unwrap();
        assert_eq!(r.exit_code, 124, "stderr: {}", r.stderr);
        assert!(!r.timed_out);
        assert!(t0.elapsed() < Duration::from_secs(2), "{:?}", t0.elapsed());
        assert_eq!(super::exec::direct_builtin_hits(), 1);
    }

    #[tokio::test]
    async fn timeout_of_cooperative_fast_builtin_returns_124_timed_out() {
        super::exec::reset_direct_builtin_hits();
        let t0 = Instant::now();
        let r = run_command_with_root_cancel(
            "awk 'BEGIN { while (1) {} }'",
            None,
            Some(50),
            None,
            None,
        )
        .await
        .unwrap();
        assert_eq!(r.exit_code, 124, "stderr: {}", r.stderr);
        assert!(r.timed_out);
        assert!(t0.elapsed() < Duration::from_secs(2), "{:?}", t0.elapsed());
        assert_eq!(super::exec::direct_builtin_hits(), 1);
    }

    #[tokio::test]
    async fn cancel_before_deadline_is_not_timed_out_but_deadline_expiry_is() {
        // Early client cancel with a far deadline: 124, timed_out == false.
        let cancel = CancelHandle::new();
        let trigger = cancel.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(30)).await;
            trigger.cancel();
        });
        super::exec::reset_direct_builtin_hits();
        let r = run_command_with_root_cancel(
            "awk 'BEGIN { while (1) {} }'",
            None,
            Some(2_000),
            None,
            Some(cancel),
        )
        .await
        .unwrap();
        assert_eq!(r.exit_code, 124, "stderr: {}", r.stderr);
        assert!(!r.timed_out, "client cancel must not report timed_out");
        assert_eq!(super::exec::direct_builtin_hits(), 1);

        // Deadline expiry with an un-cancelled handle: 124, timed_out == true.
        super::exec::reset_direct_builtin_hits();
        let r = run_command_with_root_cancel(
            "awk 'BEGIN { while (1) {} }'",
            None,
            Some(50),
            None,
            Some(CancelHandle::new()),
        )
        .await
        .unwrap();
        assert_eq!(r.exit_code, 124, "stderr: {}", r.stderr);
        assert!(r.timed_out, "deadline expiry must report timed_out");
        assert_eq!(super::exec::direct_builtin_hits(), 1);
    }

    #[tokio::test]
    async fn zero_timeout_is_deterministic_for_instant_and_fast_direct_builtins() {
        for cmd in ["echo ok", "wc -l Cargo.toml"] {
            super::exec::reset_direct_builtin_hits();
            let r = run_command_with_root_cancel(cmd, None, Some(0), None, None)
                .await
                .unwrap();
            assert_eq!(r.exit_code, 124, "{cmd}");
            assert!(r.timed_out, "{cmd}");
            assert_eq!(super::exec::direct_builtin_hits(), 1, "{cmd}");
        }
    }

    #[tokio::test]
    async fn pre_cancelled_beats_zero_timeout_and_reports_no_timeout() {
        let cancel = CancelHandle::new();
        cancel.cancel();
        super::exec::reset_direct_builtin_hits();
        let r = run_command_with_root_cancel("echo ok", None, Some(0), None, Some(cancel))
            .await
            .unwrap();
        assert_eq!(r.exit_code, 124);
        assert!(!r.timed_out);
        assert_eq!(super::exec::direct_builtin_hits(), 1);
    }

    #[tokio::test]
    async fn max_timeout_does_not_panic_or_block_instant_and_fast_direct_builtins() {
        for cmd in ["echo ok", "wc -l Cargo.toml"] {
            super::exec::reset_direct_builtin_hits();
            let r = run_command_with_root_cancel(cmd, None, Some(u64::MAX), None, None)
                .await
                .unwrap();
            assert_eq!(r.exit_code, 0, "{cmd}: {}", r.stderr);
            assert!(!r.timed_out, "{cmd}");
            assert_eq!(super::exec::direct_builtin_hits(), 1, "{cmd}");
        }
    }

    #[tokio::test]
    async fn env_preserves_piped_stdin_and_dispatches_all_builtins_in_process() {
        let base = std::env::temp_dir().join(format!("fastsh_env_pipe_dispatch_{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&base).unwrap();
        fs::write(base.join("sample.txt"), "alpha\nbeta\n").unwrap();
        let cwd_str = base.to_string_lossy().into_owned();

        let r_cat = run_command("echo hello_env | env FOO=1 cat", Some(&cwd_str), None)
            .await
            .unwrap();
        assert_eq!(r_cat.exit_code, 0, "stderr: {}", r_cat.stderr);
        assert_eq!(r_cat.stdout.trim(), "hello_env");
        assert!(!r_cat.used_external);

        let r_jq = run_command(r#"echo '{"k":77}' | env FOO=1 jq .k"#, Some(&cwd_str), None)
            .await
            .unwrap();
        assert_eq!(r_jq.exit_code, 0, "stderr: {}", r_jq.stderr);
        assert_eq!(r_jq.stdout.trim(), "77");
        assert!(!r_jq.used_external);

        let r_rg = run_command("printf 'one\\ntwo\\n' | env FOO=1 rg two", Some(&cwd_str), None)
            .await
            .unwrap();
        assert_eq!(r_rg.exit_code, 0, "stderr: {}", r_rg.stderr);
        assert_eq!(r_rg.stdout.trim(), "two");
        assert!(!r_rg.used_external);

        let r_find = run_command("env find . -maxdepth 1 -name '*.txt'", Some(&cwd_str), None)
            .await
            .unwrap();
        assert_eq!(r_find.exit_code, 0, "stderr: {}", r_find.stderr);
        assert!(r_find.stdout.contains("sample.txt"));
        assert!(!r_find.used_external, "env find must not spawn System32\\find.exe");

        let r_xargs = run_command("echo x1 x2 | env xargs echo", Some(&cwd_str), None)
            .await
            .unwrap();
        assert_eq!(r_xargs.exit_code, 0, "stderr: {}", r_xargs.stderr);
        assert_eq!(r_xargs.stdout.trim(), "x1 x2");
        assert!(!r_xargs.used_external);

        let r_test = run_command("env test -f sample.txt && env [ -f sample.txt ]", Some(&cwd_str), None)
            .await
            .unwrap();
        assert_eq!(r_test.exit_code, 0, "stderr: {}", r_test.stderr);
        assert!(!r_test.used_external);

        let r_ws = run_command("env websearch", Some(&cwd_str), None)
            .await
            .unwrap();
        assert_eq!(r_ws.exit_code, 2);
        assert!(!r_ws.used_external);
        assert!(r_ws.stderr.contains("missing query"), "{}", r_ws.stderr);

        workspace_cache::global().unwatch_root(&base);
        let _ = fs::remove_dir_all(&base);
    }

    #[tokio::test]
    async fn cwd_canonicalization_and_rm_mv_unwatch_prevent_drift_and_stale_cache() {
        let base = std::env::temp_dir().join(format!("fastsh_canon_unwatch_{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(base.join("dir_a")).unwrap();
        fs::create_dir_all(base.join("dir_b")).unwrap();
        fs::write(base.join("dir_a").join("needle.txt"), "needle_a\n").unwrap();
        fs::write(base.join("dir_b").join("needle.txt"), "needle_b\n").unwrap();

        let non_canon_cwd = base.join("dir_a").join("..").to_string_lossy().into_owned();
        let resolved = resolve_cwd(Some(&non_canon_cwd)).unwrap();
        assert_eq!(resolved, canonicalize_clean(&base).unwrap());

        let cold = run_command("rg --files", Some(&non_canon_cwd), None).await.unwrap();
        assert_eq!(cold.exit_code, 0, "stderr: {}", cold.stderr);
        let warm = run_command("rg --files", Some(&base.to_string_lossy()), None).await.unwrap();
        assert_eq!(warm.exit_code, 0);
        assert_eq!(cold.stdout, warm.stdout);

        let cwd_str = resolved.to_string_lossy().into_owned();
        let r_rm = run_command("rm -r dir_a", Some(&cwd_str), None).await.unwrap();
        assert_eq!(r_rm.exit_code, 0, "stderr: {}", r_rm.stderr);
        assert!(!base.join("dir_a").exists());

        let r_mv = run_command("mv dir_b dir_c", Some(&cwd_str), None).await.unwrap();
        assert_eq!(r_mv.exit_code, 0, "stderr: {}", r_mv.stderr);
        assert!(!base.join("dir_b").exists());
        assert!(base.join("dir_c").join("needle.txt").is_file());

        let after = run_command("rg needle", Some(&cwd_str), None).await.unwrap();
        assert_eq!(after.exit_code, 0, "stderr: {}", after.stderr);
        assert!(
            !after.stdout.contains("needle_a"),
            "stale cache returned deleted dir_a: {}",
            after.stdout
        );
        assert!(after.stdout.contains("needle_b"), "stdout: {}", after.stdout);

        workspace_cache::global().unwatch_root(&base);
        let _ = fs::remove_dir_all(&base);
    }

    #[tokio::test]
    async fn fetch_o_rejects_raw_dir_suffixes_under_root() {
        let base = std::env::temp_dir().join(format!("fastsh_fetch_dir_suffix_{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&base).unwrap();
        let cwd_str = base.to_string_lossy().into_owned();

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = tokio::spawn(async move {
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                let mut buf = [0u8; 512];
                let _ = sock.read(&mut buf).await;
                let _ = sock
                    .write_all(
                        b"HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: 2\r\nConnection: close\r\n\r\nOK",
                    )
                    .await;
            }
        });

        for flag in [
            "-o newdir/.",
            "-o newdir/",
            "-onewdir/.",
            "--output newdir/.",
            "--output=newdir/",
            r"-o newdir\.",
        ] {
            let cmd = format!("fetch {flag} http://{addr}/");
            let res = run_command_with_root(&cmd, Some(&cwd_str), Some(5_000), Some(&base))
                .await
                .unwrap();
            assert_ne!(
                res.exit_code, 0,
                "fetch `{flag}` must reject directory-suffix target instead of creating a file (stdout: {})",
                res.stdout
            );
            assert!(
                !base.join("newdir").exists(),
                "fetch `{flag}` created file `newdir`"
            );
        }

        srv.abort();
        workspace_cache::global().unwatch_root(&base);
        let _ = fs::remove_dir_all(&base);
    }

    #[tokio::test]
    async fn workspace_walk_brace_globs_excludes_ancestor_gitignore_and_symlinks() {
        let base = std::env::temp_dir().join(format!("fastsh_ww_wave2_{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(base.join("src")).unwrap();
        fs::create_dir_all(base.join("ignored_sub")).unwrap();
        fs::create_dir_all(base.join("excluded_dir")).unwrap();
        fs::write(base.join(".gitignore"), "ignored_sub/\n").unwrap();
        fs::write(base.join("src").join("app.ts"), "export const hit_ts = 1;\n").unwrap();
        fs::write(base.join("src").join("view.tsx"), "export const hit_tsx = 2;\n").unwrap();
        fs::write(base.join("src").join("note.md"), "hit_md\n").unwrap();
        fs::write(base.join("ignored_sub").join("secret.ts"), "hit_ts\n").unwrap();
        fs::write(base.join("excluded_dir").join("skip.ts"), "hit_ts\n").unwrap();

        let cwd_root = base.to_string_lossy().into_owned();
        let cwd_sub = base.join("src").to_string_lossy().into_owned();

        // 1. Brace glob `{ts,tsx}` + `!exclude` directory-subtree pruning (cold)
        let rg_brace = run_command("rg -g '*.{ts,tsx}' -g '!excluded_dir' hit_", Some(&cwd_root), None)
            .await
            .unwrap();
        assert_eq!(rg_brace.exit_code, 0, "stderr: {}", rg_brace.stderr);
        assert!(rg_brace.stdout.contains("src/app.ts"), "{}", rg_brace.stdout);
        assert!(rg_brace.stdout.contains("src/view.tsx"), "{}", rg_brace.stdout);
        assert!(!rg_brace.stdout.contains("note.md"), "{}", rg_brace.stdout);
        assert!(!rg_brace.stdout.contains("excluded_dir"), "{}", rg_brace.stdout);
        assert!(!rg_brace.stdout.contains("ignored_sub"), "{}", rg_brace.stdout);

        // 2. Populate cache with unfiltered walk, then verify warm cache hit respects `{ts,tsx}` & `!excluded_dir`
        let warm_pop = run_command("rg --files", Some(&cwd_root), None).await.unwrap();
        assert_eq!(warm_pop.exit_code, 0);
        assert!(warm_pop.hint.as_deref().unwrap_or("").contains("--hidden --no-ignore"));

        let rg_brace_warm = run_command("rg -g '*.{ts,tsx}' -g '!excluded_dir' hit_", Some(&cwd_root), None)
            .await
            .unwrap();
        assert_eq!(rg_brace_warm.exit_code, 0, "stderr: {}", rg_brace_warm.stderr);
        assert_eq!(rg_brace.stdout, rg_brace_warm.stdout);

        let fd_excl = run_command("fd -E excluded_dir -E '*.md'", Some(&cwd_root), None)
            .await
            .unwrap();
        assert_eq!(fd_excl.exit_code, 0, "stderr: {}", fd_excl.stderr);
        assert!(!fd_excl.stdout.contains("excluded_dir"), "{}", fd_excl.stdout);
        assert!(!fd_excl.stdout.contains("note.md"), "{}", fd_excl.stdout);
        assert!(fd_excl.stdout.contains("src/app.ts"), "{}", fd_excl.stdout);

        // 3. Ancestor `.gitignore` discovery when walking subdirectory `src/`
        fs::create_dir_all(base.join("src").join("node_modules").join("pkg")).unwrap();
        fs::write(
            base.join("src").join("node_modules").join("pkg").join("dep.ts"),
            "export const dep = 1;\n",
        )
        .unwrap();
        // With ancestor `.gitignore` discovered, `root_has_gitignore(&[base/src])` is true
        assert!(search::root_has_gitignore(&[base.join("src")]));
        let _ = cwd_sub;

        // 4. Symlink preservation in cache (`fd -t l` across cold and warm walks)
        #[cfg(windows)]
        {
            let link_file = base.join("src").join("link_app.ts");
            if std::os::windows::fs::symlink_file(base.join("src").join("app.ts"), &link_file).is_ok()
            {
                workspace_cache::global().unwatch_root(&base);
                let cold_l = run_command("fd -t l", Some(&cwd_root), None).await.unwrap();
                assert_eq!(cold_l.exit_code, 0, "stderr: {}", cold_l.stderr);
                assert!(cold_l.stdout.contains("link_app.ts"), "cold: {}", cold_l.stdout);
                let warm_l = run_command("fd -t l", Some(&cwd_root), None).await.unwrap();
                assert_eq!(warm_l.exit_code, 0, "stderr: {}", warm_l.stderr);
                assert!(warm_l.stdout.contains("link_app.ts"), "warm: {}", warm_l.stdout);
            }
        }

        workspace_cache::global().unwatch_root(&base);
        let _ = fs::remove_dir_all(&base);
    }

    #[tokio::test]
    async fn migrated_posix_flags_preserve_head_tail_rg_color_sed_and_diff() {
        let base = std::env::temp_dir().join(format!("fastsh_flags_wave2_{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&base).unwrap();
        fs::write(base.join("lines.txt"), "1\n2\n3\n4\n5\n6\n").unwrap();
        let cwd = base.to_string_lossy().into_owned();

        // tail -n +5, -n+5, --lines=+5, and head -3
        for cmd in [
            "tail -n +5 lines.txt",
            "tail -n+5 lines.txt",
            "tail --lines=+5 lines.txt",
        ] {
            let r = run_command(cmd, Some(&cwd), None).await.unwrap();
            assert_eq!(r.exit_code, 0, "{cmd}: {}", r.stderr);
            assert_eq!(r.stdout.replace("\r\n", "\n"), "5\n6\n", "{cmd}");
        }
        let head3 = run_command("head -3 lines.txt", Some(&cwd), None).await.unwrap();
        assert_eq!(head3.stdout.replace("\r\n", "\n"), "1\n2\n3\n");

        // rg --color and --color=never without consuming pattern
        let rg_c1 = run_command("rg --color '^5$' lines.txt", Some(&cwd), None)
            .await
            .unwrap();
        assert_eq!(rg_c1.exit_code, 0, "stderr: {}", rg_c1.stderr);
        assert!(rg_c1.stdout.contains("5"));
        let rg_c2 = run_command("rg --color=never '^5$' lines.txt", Some(&cwd), None)
            .await
            .unwrap();
        assert_eq!(rg_c2.exit_code, 0, "stderr: {}", rg_c2.stderr);
        assert!(rg_c2.stdout.contains("5"));

        // sed -Ei combined flags
        fs::write(base.join("s.txt"), "foo123\n").unwrap();
        let sed_ei = run_command("sed -Ei 's/foo([0-9]+)/bar\\1/' s.txt && cat s.txt", Some(&cwd), None)
            .await
            .unwrap();
        assert_eq!(sed_ei.exit_code, 0, "stderr: {}", sed_ei.stderr);
        assert_eq!(sed_ei.stdout.trim(), "bar123");

        let _ = fs::remove_dir_all(&base);
    }

    #[tokio::test]
    async fn escape_aware_preprocess_handles_trailing_backslash_unc_regex_and_quoted_msys() {
        assert_eq!(
            preprocess_command(r#"ls "C:\dir\\""#),
            r#"ls "C:/dir/""#
        );
        assert_eq!(
            preprocess_command(r#"ls "C:\dir\\sub\\""#),
            r#"ls "C:/dir/sub/""#
        );
        assert_eq!(
            preprocess_command(r#"ls \\server\share\dir\file.txt"#),
            r#"ls //server/share/dir/file.txt"#
        );
        assert_eq!(
            preprocess_command(r#"ls "\\server\share\My Docs\file.txt""#),
            r#"ls "//server/share/My Docs/file.txt""#
        );
        assert_eq!(
            preprocess_command(r#"ls "\\server\share\\""#),
            r#"ls "//server/share/""#
        );
        assert_eq!(preprocess_command(r#"echo "\\""#), r#"echo "\\""#);
        // Double-quoted `\\` emits one `\` unless the next char would pair with it in deno
        assert_eq!(preprocess_command(r#"echo "a\\b""#), r#"echo "a\b""#);
        assert_eq!(preprocess_command(r#"echo "a\\\(b""#), r#"echo "a\\\(b""#);
        assert_eq!(preprocess_command(r#"cat \\?\C:\foo"#), r#"cat \\?\C:\foo"#);
        assert_eq!(preprocess_command("sed /a/d file.txt"), "sed /a/d file.txt");
        assert_eq!(
            preprocess_command("sed -ne /a/p /f/data.txt"),
            "sed -ne /a/p F:/data.txt"
        );
        assert_eq!(
            preprocess_command(r#"sed -e "/a/d" "/f/My Dir/data.txt""#),
            r#"sed -e "/a/d" "F:/My Dir/data.txt""#
        );
        assert_eq!(
            preprocess_command("awk /a/{print} /f/data.txt"),
            "awk /a/{print} F:/data.txt"
        );
        assert_eq!(
            preprocess_command(r#"awk "/a/ {print}" "/f/data.txt""#),
            r#"awk "/a/ {print}" "F:/data.txt""#
        );
        assert_eq!(
            preprocess_command(r#"rg "/a/d" "/f/data.txt""#),
            r#"rg "/a/d" "F:/data.txt""#
        );
        assert_eq!(
            preprocess_command(r#"ls "/f/work/my dir/file.txt""#),
            r#"ls "F:/work/my dir/file.txt""#
        );
        assert_eq!(
            preprocess_command(r#"DIR="/c/Users/test/a b""#),
            r#"DIR="C:/Users/test/a b""#
        );
        assert_eq!(
            preprocess_command(r#"echo \"/f/not_a_quote\"; ls /f/ok"#),
            r#"echo \"/f/not_a_quote\"; ls F:/ok"#
        );

        let base = std::env::temp_dir().join(format!("fastsh_pre_exec_{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&base).unwrap();
        fs::write(base.join("d.txt"), "alpha\nbeta\ngamma\n").unwrap();
        let cwd = base.to_string_lossy().into_owned();

        let sed_unquoted = run_command("sed /a/d d.txt", Some(&cwd), None)
            .await
            .unwrap();
        assert_eq!(sed_unquoted.exit_code, 0, "stderr: {}", sed_unquoted.stderr);
        assert_eq!(sed_unquoted.stdout.replace("\r\n", "\n"), "");

        let dq_bs = run_command(r#"echo "C:\dir\\""#, Some(&cwd), None)
            .await
            .unwrap();
        assert_eq!(dq_bs.exit_code, 0, "stderr: {}", dq_bs.stderr);
        assert_eq!(dq_bs.stdout.trim(), "C:/dir/");

        let _ = fs::remove_dir_all(&base);
    }

    #[tokio::test]
    async fn arithmetic_expansion_evaluates_and_fails_closed() {
        for (cmd, want) in [
            ("echo $((1+2))", "3"),
            (r#"echo "$((10 - 3 * 2 + (8 / 4) % 3))""#, "6"),
            ("echo $((-5 + +2))", "-3"),
            ("echo $((!0 + ~0))", "0"),
            ("echo $((1 << 4 | 3))", "19"),
            ("echo $((5 > 3 && 2 <= 2 ? 42 : 99))", "42"),
            ("echo $((0x10 + 010))", "24"),
            ("echo $((2 ** 5))", "32"),
            ("echo $((1 + $((2 * 3))))", "7"),
            ("x=5; echo $((x * 3 + 1))", "16"),
            ("x=5; echo $(($x + 2))", "7"),
            ("echo $((unset_var + 4))", "4"),
            ("echo $(($(echo 6) * 7))", "42"),
            ("echo '$((1+2))'", "$((1+2))"),
            (r#"echo "\$((1+2))""#, "$((1+2))"),
        ] {
            let out = run_command(cmd, None, None).await.unwrap();
            assert_eq!(out.exit_code, 0, "{cmd}: {}", out.stderr);
            assert_eq!(out.stdout.trim_end(), want, "{cmd}: {}", out.stderr);
        }

        for bad_parse in [
            "echo $((1+))",
            "echo $((1+2",
            "echo $(( ))",
            "echo $((1/0))",
            "echo $((foo bar))",
            "echo $((1; 2))",
        ] {
            let err = run_command(bad_parse, None, None).await.unwrap_err();
            assert!(
                err.to_string().contains("shell parse error"),
                "{bad_parse}: {err}"
            );
        }

        for bad_runtime in ["x=0; echo $((1 / x))", "x=abc; echo $((x + 1))"] {
            let out = run_command(bad_runtime, None, None).await.unwrap();
            assert_ne!(out.exit_code, 0, "{bad_runtime} must fail non-zero");
            assert!(
                out.stderr.contains("arithmetic error"),
                "{bad_runtime}: {}",
                out.stderr
            );
        }
    }

    #[tokio::test]
    async fn fastsh_no_builtin_opt_out_and_fetch_websearch_help_work() {
        let base = std::env::temp_dir().join(format!("fastsh_no_builtin_{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        let bin_dir = base.join("bin");
        fs::create_dir_all(&bin_dir).unwrap();
        fs::write(bin_dir.join("awk.cmd"), "@echo off\r\necho external_awk_ok\r\n").unwrap();
        fs::write(bin_dir.join("jq.cmd"), "@echo off\r\necho external_jq_ok\r\n").unwrap();
        fs::write(base.join("sample.txt"), "hello\n").unwrap();

        let cwd = base.to_string_lossy().into_owned();
        let path_prefix = format!("{};{}", bin_dir.display(), std::env::var("PATH").unwrap_or_default());

        let r_awk = run_command(
            &format!("PATH=\"{path_prefix}\" FASTSH_NO_BUILTIN=awk,jq awk '{{print}}' sample.txt"),
            Some(&cwd),
            None,
        )
        .await
        .unwrap();
        assert_eq!(r_awk.exit_code, 0, "stderr: {}", r_awk.stderr);
        assert_eq!(r_awk.stdout.trim(), "external_awk_ok");
        assert!(r_awk.used_external);
        assert!(!r_awk.used_builtin);

        let r_jq = run_command(
            &format!("PATH=\"{path_prefix}\" FASTSH_NO_BUILTIN=awk,jq jq . sample.txt"),
            Some(&cwd),
            None,
        )
        .await
        .unwrap();
        assert_eq!(r_jq.exit_code, 0, "stderr: {}", r_jq.stderr);
        assert_eq!(r_jq.stdout.trim(), "external_jq_ok");
        assert!(r_jq.used_external);
        assert!(!r_jq.used_builtin);

        // Non-opted-out builtin (`rg`) still runs in-process
        let r_rg = run_command(
            &format!("PATH=\"{path_prefix}\" FASTSH_NO_BUILTIN=awk,jq rg hello sample.txt"),
            Some(&cwd),
            None,
        )
        .await
        .unwrap();
        assert_eq!(r_rg.exit_code, 0, "stderr: {}", r_rg.stderr);
        assert_eq!(r_rg.stdout.trim(), "1:hello");
        assert!(!r_rg.used_external);
        assert!(r_rg.used_builtin);

        // Wildcard opt-out preserves essential shell control flow (`cd`, `echo`, `unset`)
        let r_star = run_command(
            &format!("export PATH=\"{path_prefix}\"; export FASTSH_NO_BUILTIN=*; sh_check=ok; cd bin && echo $sh_check && cd .. && awk x"),
            Some(&cwd),
            None,
        )
        .await
        .unwrap();
        assert_eq!(r_star.exit_code, 0, "stderr: {}", r_star.stderr);
        assert!(r_star.stdout.contains("external_awk_ok"), "{}", r_star.stdout);

        // `unset FASTSH_NO_BUILTIN` restores built-in execution
        let r_unset = run_command(
            &format!("export PATH=\"{path_prefix}\"; export FASTSH_NO_BUILTIN=awk; unset FASTSH_NO_BUILTIN; awk '{{print \"bi_\" $0}}' sample.txt"),
            Some(&cwd),
            None,
        )
        .await
        .unwrap();
        assert_eq!(r_unset.exit_code, 0, "stderr: {}", r_unset.stderr);
        assert_eq!(r_unset.stdout.trim(), "bi_hello");
        assert!(!r_unset.used_external);

        // `env -i` drops FASTSH_NO_BUILTIN; `env FASTSH_NO_BUILTIN=awk` enables it
        let r_env_opt = run_command(
            &format!("PATH=\"{path_prefix}\" env FASTSH_NO_BUILTIN=awk awk x"),
            Some(&cwd),
            None,
        )
        .await
        .unwrap();
        assert_eq!(r_env_opt.exit_code, 0, "stderr: {}", r_env_opt.stderr);
        assert_eq!(r_env_opt.stdout.trim(), "external_awk_ok");

        let r_env_i = run_command(
            &format!("FASTSH_NO_BUILTIN=awk env -i PATH=\"{path_prefix}\" awk '{{print \"bi_\" $0}}' sample.txt"),
            Some(&cwd),
            None,
        )
        .await
        .unwrap();
        assert_eq!(r_env_i.exit_code, 0, "stderr: {}", r_env_i.stderr);
        assert_eq!(r_env_i.stdout.trim(), "bi_hello");
        assert!(!r_env_i.used_external);

        // `fetch --help` / `websearch --help`
        for cmd in [
            "fetch --help",
            "fetch -h",
            "env fetch --help",
            "websearch --help",
            "websearch -h",
            "env websearch -h",
        ] {
            let h = run_command(cmd, Some(&cwd), None).await.unwrap();
            assert_eq!(h.exit_code, 0, "{cmd}: {}", h.stderr);
            assert!(h.stdout.contains("Usage:"), "{cmd}: {}", h.stdout);
            assert!(h.stderr.is_empty(), "{cmd}: {}", h.stderr);
            assert_eq!(h.web_hits, 0, "{cmd} must not hit network");
        }

        workspace_cache::global().unwatch_root(&base);
        let _ = fs::remove_dir_all(&base);
    }

    #[tokio::test]
    async fn coreutils_p1_sed_diff_sort_uniq_tail_wc_cd_work() {
        let base = std::env::temp_dir().join(format!("fastsh_coreutils_w3_{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(base.join("sub_a")).unwrap();
        fs::create_dir_all(base.join("sub_b")).unwrap();
        let cwd = base.to_string_lossy().into_owned();

        // 1. sed -i: CRLF preservation, cache invalidation, BSD `sed -i ''`, combined flags, empty regex reuse
        fs::write(base.join("crlf.txt"), b"foo 1\r\nbar 2\r\n").unwrap();
        let r_warm = run_command("rg foo crlf.txt", Some(&cwd), None).await.unwrap();
        assert_eq!(r_warm.exit_code, 0);

        let r_sed_crlf = run_command("sed -i '' '/foo/s//baz/' crlf.txt", Some(&cwd), None)
            .await
            .unwrap();
        assert_eq!(r_sed_crlf.exit_code, 0, "stderr: {}", r_sed_crlf.stderr);
        assert_eq!(fs::read(base.join("crlf.txt")).unwrap(), b"baz 1\r\nbar 2\r\n");

        let r_after = run_command("rg baz crlf.txt", Some(&cwd), None).await.unwrap();
        assert_eq!(r_after.exit_code, 0, "cache must be invalidated after sed -i");

        let r_sed_ne = run_command("sed -ne '2p' crlf.txt", Some(&cwd), None)
            .await
            .unwrap();
        assert_eq!(r_sed_ne.stdout.trim(), "bar 2");

        let r_sed_rn = run_command("sed -rn 's/^bar ([0-9]+)/n=\\1/p' crlf.txt", Some(&cwd), None)
            .await
            .unwrap();
        assert_eq!(r_sed_rn.stdout.trim(), "n=2");

        let r_sed_esc = run_command_with_root(
            "sed -i 's/a/b/' ../escaped.txt",
            Some(&cwd),
            None,
            Some(&base),
        )
        .await
        .unwrap();
        assert_eq!(r_sed_esc.exit_code, 1);
        assert!(r_sed_esc.stderr.contains("[blocked by --root"));

        // 2. diff: CRLF vs LF, -uN, -uw, -qi, stdin `-`, `\ No newline at end of file`, O(N) large hunk perf
        fs::write(base.join("lf.txt"), b"alpha\nbeta\n").unwrap();
        fs::write(base.join("crlf2.txt"), b"alpha\r\nbeta\r\n").unwrap();
        let r_diff_crlf = run_command("diff -u lf.txt crlf2.txt", Some(&cwd), None)
            .await
            .unwrap();
        assert_eq!(r_diff_crlf.exit_code, 1);
        let r_diff_uw = run_command("diff -uw lf.txt crlf2.txt", Some(&cwd), None)
            .await
            .unwrap();
        assert_eq!(r_diff_uw.exit_code, 0, "stdout: {}", r_diff_uw.stdout);

        let r_diff_un = run_command("diff -uN lf.txt absent.txt", Some(&cwd), None)
            .await
            .unwrap();
        assert_eq!(r_diff_un.exit_code, 1, "stderr: {}", r_diff_un.stderr);
        assert!(r_diff_un.stdout.contains("-alpha"));

        fs::write(base.join("upper.txt"), "ALPHA\nBETA\n").unwrap();
        let r_diff_qi = run_command("diff -qi lf.txt upper.txt", Some(&cwd), None)
            .await
            .unwrap();
        assert_eq!(r_diff_qi.exit_code, 0);

        let r_diff_stdin = run_command("printf 'alpha\\nbeta\\n' | diff -u - lf.txt", Some(&cwd), None)
            .await
            .unwrap();
        assert_eq!(r_diff_stdin.exit_code, 0, "stderr: {}", r_diff_stdin.stderr);

        fs::write(base.join("no_nl1.txt"), b"line1\nline2").unwrap();
        fs::write(base.join("no_nl2.txt"), b"line1\nline2\n").unwrap();
        let r_diff_nonl = run_command("diff -u no_nl1.txt no_nl2.txt", Some(&cwd), None)
            .await
            .unwrap();
        assert_eq!(r_diff_nonl.exit_code, 1);
        assert!(
            r_diff_nonl.stdout.contains("\\ No newline at end of file"),
            "{}",
            r_diff_nonl.stdout
        );

        let mut big_a = String::new();
        let mut big_b = String::new();
        for i in 0..6000 {
            if i % 5 == 0 {
                big_a.push_str(&format!("old_{i}\n"));
                big_b.push_str(&format!("new_{i}\n"));
            } else {
                big_a.push_str(&format!("same_{i}\n"));
                big_b.push_str(&format!("same_{i}\n"));
            }
        }
        fs::write(base.join("big_a.txt"), &big_a).unwrap();
        fs::write(base.join("big_b.txt"), &big_b).unwrap();
        let t_diff = Instant::now();
        let r_big_diff = run_command("diff -U0 big_a.txt big_b.txt", Some(&cwd), None)
            .await
            .unwrap();
        assert_eq!(r_big_diff.exit_code, 1);
        assert!(
            t_diff.elapsed() < Duration::from_secs(2),
            "O(N) diff took too long: {:?}",
            t_diff.elapsed()
        );

        // 3. sort: per-key -k flags without global flag bleed
        let r_sort_keys = run_command(
            "printf 'b 10\\na 10\\nc 2\\n' | sort -k 2,2nr -k 1,1",
            Some(&cwd),
            None,
        )
        .await
        .unwrap();
        assert_eq!(r_sort_keys.exit_code, 0, "stderr: {}", r_sort_keys.stderr);
        assert_eq!(
            r_sort_keys.stdout.lines().collect::<Vec<_>>(),
            vec!["a 10", "b 10", "c 2"]
        );

        // 4. uniq: positional OUTPUT file (fenced + atomic)
        fs::write(base.join("u_in.txt"), "x\nx\ny\nz\nz\n").unwrap();
        let r_uniq_out = run_command_with_root(
            "uniq -c u_in.txt u_out.txt",
            Some(&cwd),
            None,
            Some(&base),
        )
        .await
        .unwrap();
        assert_eq!(r_uniq_out.exit_code, 0, "stderr: {}", r_uniq_out.stderr);
        assert!(r_uniq_out.stdout.is_empty());
        let u_out_txt = fs::read_to_string(base.join("u_out.txt")).unwrap();
        assert!(u_out_txt.contains("2 x") && u_out_txt.contains("1 y") && u_out_txt.contains("2 z"));

        let r_uniq_esc = run_command_with_root(
            "uniq u_in.txt ../escaped_uniq.txt",
            Some(&cwd),
            None,
            Some(&base),
        )
        .await
        .unwrap();
        assert_eq!(r_uniq_esc.exit_code, 1);
        assert!(r_uniq_esc.stderr.contains("[blocked by --root"));

        // 5. tail: EOF reverse seek on multi-MB file
        let mut huge = vec![b'a'; 256 * 1024];
        huge.push(b'\n');
        let mut huge_file = Vec::with_capacity(huge.len() * 8);
        for _ in 0..8 {
            huge_file.extend_from_slice(&huge);
        }
        huge_file.extend_from_slice(b"tail_line_1\ntail_line_2\ntail_line_3\n");
        fs::write(base.join("huge.log"), &huge_file).unwrap();
        let r_tail_n = run_command("tail -n 2 huge.log", Some(&cwd), None)
            .await
            .unwrap();
        assert_eq!(r_tail_n.exit_code, 0, "stderr: {}", r_tail_n.stderr);
        assert_eq!(r_tail_n.stdout, "tail_line_2\ntail_line_3\n");
        let r_tail_c = run_command("tail -c 12 huge.log", Some(&cwd), None)
            .await
            .unwrap();
        assert_eq!(r_tail_c.stdout, "tail_line_3\n");

        // 6. wc: streaming --lines / --words / --bytes / --chars across >64 KiB boundary
        let mut utf8_chunk = "あ".repeat(21_845); // 65,535 bytes (exact 64 KiB - 1)
        utf8_chunk.push_str("漢字\n"); // splits '漢' across 65536 boundary
        fs::write(base.join("utf8_64k.txt"), utf8_chunk.as_bytes()).unwrap();
        let r_wc_m = run_command("wc -m utf8_64k.txt", Some(&cwd), None).await.unwrap();
        assert_eq!(r_wc_m.exit_code, 0);
        assert!(r_wc_m.stdout.trim().starts_with("21848 "), "{}", r_wc_m.stdout);
        let r_wc_flags = run_command(
            "wc --lines --words --bytes lf.txt",
            Some(&cwd),
            None,
        )
        .await
        .unwrap();
        assert_eq!(r_wc_flags.exit_code, 0);
        assert!(r_wc_flags.stdout.contains("2") && r_wc_flags.stdout.contains("11"));

        // 7. cd - & OLDPWD (both without and with --root)
        let r_cd_no_root = run_command("cd sub_a && cd ../sub_b && cd - && pwd", Some(&cwd), None)
            .await
            .unwrap();
        assert_eq!(r_cd_no_root.exit_code, 0, "stderr: {}", r_cd_no_root.stderr);
        let lines: Vec<&str> = r_cd_no_root.stdout.lines().collect();
        assert_eq!(lines.len(), 2, "{}", r_cd_no_root.stdout);
        assert!(lines[0].ends_with("sub_a"), "{lines:?}");
        assert!(lines[1].ends_with("sub_a"), "{lines:?}");

        let r_cd_root = run_command_with_root(
            "cd sub_a && cd ../sub_b && cd - && echo $OLDPWD",
            Some(&cwd),
            None,
            Some(&base),
        )
        .await
        .unwrap();
        assert_eq!(r_cd_root.exit_code, 0, "stderr: {}", r_cd_root.stderr);
        let root_lines: Vec<&str> = r_cd_root.stdout.lines().collect();
        assert_eq!(root_lines.len(), 2, "{root_lines:?}");
        assert!(root_lines[0].ends_with("sub_a"));
        assert!(root_lines[1].ends_with("sub_b"));

        let r_cd_unset = run_command("unset OLDPWD; cd -", Some(&cwd), None)
            .await
            .unwrap();
        assert_eq!(r_cd_unset.exit_code, 1);
        assert!(r_cd_unset.stderr.contains("OLDPWD not set"));

        let r_cd_root_esc = run_command_with_root(
            "export OLDPWD=..; cd -",
            Some(&cwd),
            None,
            Some(&base),
        )
        .await
        .unwrap();
        assert_eq!(r_cd_root_esc.exit_code, 1);
        assert!(r_cd_root_esc.stderr.contains("[blocked by --root"));

        workspace_cache::global().unwatch_root(&base);
        let _ = fs::remove_dir_all(&base);
    }

    #[tokio::test]
    async fn track1_repairs_sed_i_arith_min_bracket_optout_and_wc_split_utf8() {
        // 1. `sed -i '' /a/d file` must not mangle `/a/d` into `A:/d`
        assert_eq!(
            preprocess_command("sed -i '' /a/d /f/file.txt"),
            "sed -i '' /a/d F:/file.txt"
        );
        assert_eq!(
            preprocess_command("sed -i.bak /a/d /f/file.txt"),
            "sed -i.bak /a/d F:/file.txt"
        );
        assert_eq!(
            preprocess_command("sed -i '' -e /a/d /f/file.txt"),
            "sed -i '' -e /a/d F:/file.txt"
        );
        assert_eq!(
            preprocess_command("sed -i .bak /a/d /f/file.txt"),
            "sed -i .bak /a/d F:/file.txt"
        );
        assert_eq!(
            preprocess_command("sed -i /a/d /f/file.txt"),
            "sed -i /a/d F:/file.txt"
        );

        let base = std::env::temp_dir().join(format!("fastsh_t1_repairs_{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&base).unwrap();
        let cwd = base.to_string_lossy().into_owned();

        fs::write(base.join("s1.txt"), "a\nb\n").unwrap();
        let r_sed1 = run_command("sed -i '' /a/d s1.txt", Some(&cwd), None)
            .await
            .unwrap();
        assert_eq!(r_sed1.exit_code, 0, "stderr: {}", r_sed1.stderr);
        assert_eq!(fs::read_to_string(base.join("s1.txt")).unwrap(), "b\n");

        fs::write(base.join("s2.txt"), "a\nb\n").unwrap();
        let r_sed2 = run_command("sed -i.bak /a/d s2.txt", Some(&cwd), None)
            .await
            .unwrap();
        assert_eq!(r_sed2.exit_code, 0, "stderr: {}", r_sed2.stderr);
        assert_eq!(fs::read_to_string(base.join("s2.txt")).unwrap(), "b\n");
        assert_eq!(fs::read_to_string(base.join("s2.txt.bak")).unwrap(), "a\nb\n");

        fs::write(base.join("s3.txt"), "a\nb\n").unwrap();
        let r_sed3 = run_command("sed -i '' -e /a/d s3.txt", Some(&cwd), None)
            .await
            .unwrap();
        assert_eq!(r_sed3.exit_code, 0, "stderr: {}", r_sed3.stderr);
        assert_eq!(fs::read_to_string(base.join("s3.txt")).unwrap(), "b\n");

        // 2. `$(( -9223372036854775808 ))` (`i64::MIN`) evaluates cleanly; overflows fail cleanly
        for cmd in [
            "echo $(( -9223372036854775808 ))",
            "echo $(( -(9223372036854775808) ))",
            "echo $(( -0x8000000000000000 ))",
        ] {
            let out = run_command(cmd, Some(&cwd), None).await.unwrap();
            assert_eq!(out.exit_code, 0, "{cmd}: {}", out.stderr);
            assert_eq!(out.stdout.trim(), "-9223372036854775808", "{cmd}");
        }

        for bad_compile in [
            "echo $(( +9223372036854775808 ))",
            "echo $(( -(-9223372036854775808) ))",
            "echo $(( -9223372036854775808 / -1 ))",
        ] {
            let err = run_command(bad_compile, Some(&cwd), None).await.unwrap_err();
            assert!(
                err.to_string().contains("shell parse error"),
                "{bad_compile}: {err}"
            );
        }

        for bad_runtime in [
            "x=-9223372036854775808; echo $(( -x ))",
            "x=-1; echo $(( -9223372036854775808 / x ))",
        ] {
            let out = run_command(bad_runtime, Some(&cwd), None).await.unwrap();
            assert_ne!(out.exit_code, 0, "{bad_runtime}");
            assert!(
                out.stderr.contains("arithmetic error"),
                "{bad_runtime}: {}",
                out.stderr
            );
        }

        // 3. `FASTSH_NO_BUILTIN=1` must not disable `[` (or `test` under `--root`)
        let r_bracket = run_command("FASTSH_NO_BUILTIN=1 [ -d . ] && echo yes", Some(&cwd), None)
            .await
            .unwrap();
        assert_eq!(r_bracket.exit_code, 0, "stderr: {}", r_bracket.stderr);
        assert_eq!(r_bracket.stdout.trim(), "yes");

        let r_bracket_root = run_command_with_root(
            "FASTSH_NO_BUILTIN=1 [ -d . ] && FASTSH_NO_BUILTIN=1 test -d . && echo yes",
            Some(&cwd),
            None,
            Some(&base),
        )
        .await
        .unwrap();
        assert_eq!(r_bracket_root.exit_code, 0, "stderr: {}", r_bracket_root.stderr);
        assert_eq!(r_bracket_root.stdout.trim(), "yes");

        // 4. `wc -m` across 64 KiB boundary must not double-count split invalid UTF-8
        let mut split_bad = vec![b'a'; 65_534];
        split_bad.extend_from_slice(b"\xf0\x9f\x80\x41");
        fs::write(base.join("split_bad_utf8.bin"), &split_bad).unwrap();
        let r_wc_split = run_command("wc -m split_bad_utf8.bin", Some(&cwd), None)
            .await
            .unwrap();
        assert_eq!(r_wc_split.exit_code, 0, "stderr: {}", r_wc_split.stderr);
        assert!(
            r_wc_split.stdout.trim().starts_with("65536 "),
            "{}",
            r_wc_split.stdout
        );

        let mut single_bad = vec![b'a'; 10];
        single_bad.extend_from_slice(b"\xf0\x9f\x80\x41");
        fs::write(base.join("single_bad_utf8.bin"), &single_bad).unwrap();
        let r_wc_single = run_command("wc -m single_bad_utf8.bin", Some(&cwd), None)
            .await
            .unwrap();
        assert_eq!(r_wc_single.exit_code, 0, "stderr: {}", r_wc_single.stderr);
        assert!(
            r_wc_single.stdout.trim().starts_with("12 "),
            "{}",
            r_wc_single.stdout
        );

        workspace_cache::global().unwatch_root(&base);
        let _ = fs::remove_dir_all(&base);
    }

    #[tokio::test]
    async fn fd_lone_existing_dir_positional_lists_directory_and_rg_fast_reject_handles_crlf() {
        let base = std::env::temp_dir().join(format!("fastsh_fd_rg_p22_{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        let target_dir = base.join("apps").join("src");
        let other_dir = base.join("other_dir_with_src_name");
        fs::create_dir_all(&target_dir).unwrap();
        fs::create_dir_all(&other_dir).unwrap();
        fs::write(target_dir.join("main.rs"), "line1\r\nhello\r\nworld\r\n").unwrap();
        fs::write(target_dir.join("lib.rs"), "no_match_here\r\n").unwrap();
        fs::write(other_dir.join("decoy_src_file.txt"), "decoy").unwrap();
        let cwd = base.to_string_lossy().into_owned();

        // 1. Lone relative existing directory positional lists files inside `apps/src`, NOT matching `decoy_src_file.txt`
        let r_fd_rel = run_command("fd -H --no-ignore -t f apps/src", Some(&cwd), None)
            .await
            .unwrap();
        assert_eq!(r_fd_rel.exit_code, 0, "stderr: {}", r_fd_rel.stderr);
        assert!(r_fd_rel.stdout.contains("main.rs"), "{}", r_fd_rel.stdout);
        assert!(r_fd_rel.stdout.contains("lib.rs"), "{}", r_fd_rel.stdout);
        assert!(!r_fd_rel.stdout.contains("decoy_src_file.txt"), "{}", r_fd_rel.stdout);

        // 2. Lone absolute directory positional works identically
        let abs_src = target_dir.to_string_lossy().replace('\\', "/");
        let r_fd_abs = run_command(&format!("fd -H --no-ignore -t f \"{abs_src}\""), Some(&cwd), None)
            .await
            .unwrap();
        assert_eq!(r_fd_abs.exit_code, 0, "stderr: {}", r_fd_abs.stderr);
        assert!(r_fd_abs.stdout.contains("main.rs"), "{}", r_fd_abs.stdout);
        assert!(r_fd_abs.stdout.contains("lib.rs"), "{}", r_fd_abs.stdout);

        // 3. `fd <pattern> <dir>` still filters by regex pattern
        let r_fd_pat = run_command("fd main apps/src", Some(&cwd), None)
            .await
            .unwrap();
        assert_eq!(r_fd_pat.exit_code, 0);
        assert!(r_fd_pat.stdout.contains("main.rs"));
        assert!(!r_fd_pat.stdout.contains("lib.rs"));

        // 4. Warm `rg` with SIMD fast-reject still matches `^hello$` on CRLF files and skips non-matching cached files
        let r_rg1 = run_command("rg -n \"^hello$\" apps/src", Some(&cwd), None)
            .await
            .unwrap();
        assert_eq!(r_rg1.exit_code, 0, "stderr: {}", r_rg1.stderr);
        assert!(r_rg1.stdout.contains("2:hello"), "{}", r_rg1.stdout);

        let r_rg2 = run_command("rg -n \"^hello$\" apps/src", Some(&cwd), None)
            .await
            .unwrap();
        assert_eq!(r_rg2.exit_code, 0, "stderr: {}", r_rg2.stderr);
        assert!(r_rg2.stdout.contains("2:hello"), "{}", r_rg2.stdout);

        workspace_cache::global().unwatch_root(&base);
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn is_readonly_external_classifies_readonly_and_mutating_commands() {
        use std::ffi::OsString;
        let os = |xs: &[&str]| -> Vec<OsString> { xs.iter().map(OsString::from).collect() };

        // Read-only commands
        assert!(exec::is_readonly_external("rg", &os(&["needle", "."])));
        assert!(exec::is_readonly_external(r"C:\tools\RG.EXE", &os(&["-n", "foo"])));
        assert!(exec::is_readonly_external("git", &os(&["status"])));
        assert!(exec::is_readonly_external(
            "git.exe",
            &os(&["-C", "sub", "--no-pager", "log", "-n", "5"])
        ));
        assert!(exec::is_readonly_external(
            "git",
            &os(&["-c", "color.ui=false", "diff", "HEAD~1"])
        ));
        assert!(exec::is_readonly_external(
            "git",
            &os(&["--git-dir=.git", "--work-tree=.", "show", "HEAD"])
        ));
        assert!(exec::is_readonly_external("git", &os(&["branch", "--show-current"])));
        assert!(exec::is_readonly_external("git", &os(&["branch"])));
        assert!(exec::is_readonly_external("git", &os(&["tag", "-l"])));
        assert!(exec::is_readonly_external("git", &os(&["remote", "-v"])));
        assert!(exec::is_readonly_external("git", &os(&["config", "--get", "user.name"])));
        assert!(exec::is_readonly_external(
            "git",
            &os(&["config", "--get-all", "user.name"])
        ));
        assert!(exec::is_readonly_external("git", &os(&["config", "--list"])));
        assert!(exec::is_readonly_external("foo", &os(&["--version"])));
        assert!(exec::is_readonly_external("foo.exe", &os(&["-V"])));
        assert!(exec::is_readonly_external("foo", &os(&["--help"])));
        assert!(exec::is_readonly_external("foo", &os(&["-h"])));
        assert!(exec::is_readonly_external("where", &os(&["git"])));

        // Non-readonly (fail-closed) commands
        assert!(!exec::is_readonly_external("python", &os(&["script.py"])));
        assert!(!exec::is_readonly_external("git", &os(&["checkout", "main"])));
        assert!(!exec::is_readonly_external("git", &os(&["commit", "-m", "msg"])));
        assert!(!exec::is_readonly_external("git", &os(&["branch", "new-branch"])));
        assert!(!exec::is_readonly_external("git", &os(&["branch", "-D", "old"])));
        assert!(!exec::is_readonly_external("git", &os(&["tag", "v1.0"])));
        assert!(!exec::is_readonly_external(
            "git",
            &os(&["remote", "add", "origin", "url"])
        ));
        assert!(!exec::is_readonly_external("git", &os(&["config", "user.name", "Bob"])));
        assert!(!exec::is_readonly_external(
            "git",
            &os(&["diff", "--output=out.patch"])
        ));
        assert!(!exec::is_readonly_external("cmd", &os(&["/c", "echo hi > a.txt"])));
        assert!(!exec::is_readonly_external("cmd.exe", &os(&["/c", "dir"])));
    }

    #[tokio::test]
    async fn unrooted_cd_redirect_invalidates_cached_file_immediately() {
        let base = std::env::temp_dir().join(format!("fastsh_m8_cd_redir_{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        let sub = base.join("sub");
        fs::create_dir_all(&sub).unwrap();
        let data = sub.join("data.txt");
        fs::write(&data, "initial_old\n").unwrap();
        let base_clean = canonicalize_clean(&base).unwrap();
        let data_clean = canonicalize_clean(&data).unwrap();
        let cwd_s = base_clean.to_string_lossy().into_owned();

        // Prime cache and arm watcher via rg
        let prime = run_command("rg initial_old .", Some(&cwd_s), None).await.unwrap();
        assert_eq!(prime.exit_code, 0, "stderr: {}", prime.stderr);
        assert!(
            workspace_cache::global().get_cached_bytes(&data_clean).is_some(),
            "expected sub/data.txt to be cached after initial rg"
        );

        // Unrooted `cd sub && echo updated > data.txt` must track sim_cwd and evict sub/data.txt immediately
        let mut_res = run_command("cd sub && echo updated > data.txt", Some(&cwd_s), None)
            .await
            .unwrap();
        assert_eq!(mut_res.exit_code, 0, "stderr: {}", mut_res.stderr);
        assert!(
            workspace_cache::global().get_cached_bytes(&data_clean).is_none(),
            "cached sub/data.txt should be invalidated immediately after unrooted cd + redirect"
        );

        let after = run_command("rg updated .", Some(&cwd_s), None).await.unwrap();
        assert_eq!(after.exit_code, 0, "stderr: {}", after.stderr);
        assert!(after.stdout.contains("updated"), "stdout: {}", after.stdout);

        workspace_cache::global().unwatch_root(&base_clean);
        let _ = fs::remove_dir_all(&base);
    }

    #[tokio::test]
    async fn external_mutating_command_invalidates_cached_file_for_subsequent_rg() {
        let base = std::env::temp_dir().join(format!("fastsh_m8_ext_inv_{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&base).unwrap();
        let data = base.join("data.txt");
        fs::write(&data, "ext_old\n").unwrap();
        let base_clean = canonicalize_clean(&base).unwrap();
        let data_clean = canonicalize_clean(&data).unwrap();
        let cwd_s = base_clean.to_string_lossy().into_owned();

        // Prime cache and arm watcher via rg
        let prime = run_command("rg ext_old .", Some(&cwd_s), None).await.unwrap();
        assert_eq!(prime.exit_code, 0, "stderr: {}", prime.stderr);
        assert!(
            workspace_cache::global().get_cached_bytes(&data_clean).is_some(),
            "expected data.txt to be cached after initial rg"
        );

        // External non-readonly command modifies data.txt -> must invalidate cache immediately
        let ext = run_command(r#"cmd /c "echo ext_new > data.txt""#, Some(&cwd_s), None)
            .await
            .unwrap();
        assert_eq!(ext.exit_code, 0, "stderr: {}", ext.stderr);
        assert!(
            workspace_cache::global().get_cached_bytes(&data_clean).is_none(),
            "cached data.txt should be invalidated immediately after external mutating command"
        );

        let after = run_command("rg ext_new .", Some(&cwd_s), None).await.unwrap();
        assert_eq!(after.exit_code, 0, "stderr: {}", after.stderr);
        assert!(after.stdout.contains("ext_new"), "stdout: {}", after.stdout);

        workspace_cache::global().unwatch_root(&base_clean);
        let _ = fs::remove_dir_all(&base);
    }

    #[tokio::test]
    async fn tr_rejects_inverted_ranges_and_echo_supports_flags_and_raw_escapes() {
        // 1. `tr` rejects inverted ranges in set1 and set2, while ascending and escaped ranges succeed
        let tr_inv = run_command("printf 'abc' | tr z-a A-Z", None, None).await.unwrap();
        assert_eq!(tr_inv.exit_code, 1, "stdout={} stderr={}", tr_inv.stdout, tr_inv.stderr);
        assert!(
            tr_inv.stderr.contains("reverse collating sequence order"),
            "stderr={}",
            tr_inv.stderr
        );

        let tr_inv2 = run_command("printf 'abc' | tr a-c z-a", None, None).await.unwrap();
        assert_eq!(tr_inv2.exit_code, 1, "stdout={} stderr={}", tr_inv2.stdout, tr_inv2.stderr);
        assert!(
            tr_inv2.stderr.contains("reverse collating sequence order"),
            "stderr={}",
            tr_inv2.stderr
        );

        let tr_asc = run_command("printf 'abc' | tr a-z A-Z", None, None).await.unwrap();
        assert_eq!(tr_asc.exit_code, 0, "stderr={}", tr_asc.stderr);
        assert_eq!(tr_asc.stdout, "ABC");

        let tr_esc = run_command(r#"printf 'z-a' | tr 'z\-a' '123'"#, None, None)
            .await
            .unwrap();
        assert_eq!(tr_esc.exit_code, 0, "stderr={}", tr_esc.stderr);
        assert_eq!(tr_esc.stdout, "123");

        // 2. `echo` flags (`-n`, `-e`, `-E`, literal non-flag `-z`) and escape decoding
        let e_n = run_command("echo -n hi", None, None).await.unwrap();
        assert_eq!(e_n.exit_code, 0, "stderr={}", e_n.stderr);
        assert_eq!(e_n.stdout, "hi");

        let e_oct_hex_esc = run_command(r#"echo -e '\0101\x42\e[0m'"#, None, None)
            .await
            .unwrap();
        assert_eq!(e_oct_hex_esc.exit_code, 0, "stderr={}", e_oct_hex_esc.stderr);
        assert_eq!(e_oct_hex_esc.stdout, "AB\x1b[0m\n");

        let e_bad_hex = run_command(r#"echo -e '\xZZ'"#, None, None).await.unwrap();
        assert_eq!(e_bad_hex.exit_code, 0, "stderr={}", e_bad_hex.stderr);
        assert_eq!(e_bad_hex.stdout, "\\xZZ\n");

        let e_c = run_command(r#"echo -e 'hi\cignored'"#, None, None).await.unwrap();
        assert_eq!(e_c.exit_code, 0, "stderr={}", e_c.stderr);
        assert_eq!(e_c.stdout, "hi");

        let e_nul = run_command(r#"echo -ne '\0' | wc -c"#, None, None).await.unwrap();
        assert_eq!(e_nul.exit_code, 0, "stderr={}", e_nul.stderr);
        assert_eq!(e_nul.stdout.trim(), "1");

        let e_raw = run_command(r#"echo -ne '\x80' | wc -c"#, None, None).await.unwrap();
        assert_eq!(e_raw.exit_code, 0, "stderr={}", e_raw.stderr);
        assert_eq!(e_raw.stdout.trim(), "1");

        let e_cap_e = run_command(r#"echo -E 'a\nb'"#, None, None).await.unwrap();
        assert_eq!(e_cap_e.exit_code, 0, "stderr={}", e_cap_e.stderr);
        assert_eq!(e_cap_e.stdout, "a\\nb\n");

        let e_lit_flag = run_command("echo -z foo", None, None).await.unwrap();
        assert_eq!(e_lit_flag.exit_code, 0, "stderr={}", e_lit_flag.stderr);
        assert_eq!(e_lit_flag.stdout, "-z foo\n");
    }

    #[tokio::test]
    async fn rg_no_messages_and_unsupported_flag_fallback_and_safety_fences() {
        let base = std::env::temp_dir().join(format!("fastsh_rg_fallback_{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        let bin_dir = base.join("bin");
        fs::create_dir_all(&bin_dir).unwrap();
        fs::write(base.join("sample.txt"), "hello world\nhello again\n").unwrap();
        fs::write(
            bin_dir.join("rg.cmd"),
            "@echo off\r\necho external_rg_fallback %*\r\n",
        )
        .unwrap();
        fs::write(
            bin_dir.join("sort.cmd"),
            "@echo off\r\necho external_sort_fallback %*\r\n",
        )
        .unwrap();

        let cwd = base.to_string_lossy().into_owned();
        let path_prefix = format!(
            "{};{}",
            bin_dir.display(),
            std::env::var("PATH").unwrap_or_default()
        );

        // 1. `rg --no-messages` runs natively in-process, suppresses open/read errors on stderr, keeps exit code 2
        let r_nomsg = run_command(
            "rg -c --no-messages hello sample.txt missing_file.txt",
            Some(&cwd),
            None,
        )
        .await
        .unwrap();
        assert_eq!(r_nomsg.exit_code, 2, "stderr: {}", r_nomsg.stderr);
        assert!(r_nomsg.stderr.is_empty(), "expected suppressed stderr, got: {}", r_nomsg.stderr);
        assert!(r_nomsg.stdout.contains("sample.txt:2"), "{}", r_nomsg.stdout);
        assert!(!r_nomsg.used_external);

        // 2. Unsupported flag in pipeline falls back cleanly to external `rg.cmd` and notes fallback on stderr
        let r_pipe = run_command(
            &format!("PATH=\"{path_prefix}\" rg --pcre2 hello sample.txt | wc -l"),
            Some(&cwd),
            None,
        )
        .await
        .unwrap();
        assert_eq!(r_pipe.exit_code, 0, "stderr: {}", r_pipe.stderr);
        assert_eq!(r_pipe.stdout.trim(), "1");
        assert!(r_pipe.used_external);
        assert!(
            r_pipe.stderr.contains("falling back to external 'rg'"),
            "stderr: {}",
            r_pipe.stderr
        );

        // 3. Piped stdin + unsupported flag hands stdin unconsumed to external fallback
        let r_stdin_fb = run_command(
            &format!("echo hi_there | PATH=\"{path_prefix}\" rg --pcre2 hi"),
            Some(&cwd),
            None,
        )
        .await
        .unwrap();
        assert_eq!(r_stdin_fb.exit_code, 0, "stderr: {}", r_stdin_fb.stderr);
        assert!(r_stdin_fb.stdout.contains("external_rg_fallback --pcre2 hi"), "{}", r_stdin_fb.stdout);

        // 4. With `--root` active, unsupported flag MUST NOT bypass `--root` fence to external binary
        let r_fenced = run_command_with_root(
            "rg --pcre2 hello sample.txt",
            Some(&cwd),
            None,
            Some(&base),
        )
        .await
        .unwrap();
        assert_eq!(r_fenced.exit_code, 2);
        assert!(!r_fenced.used_external);
        assert!(r_fenced.stderr.contains("unsupported flag '--pcre2'"), "{}", r_fenced.stderr);

        // 5. Missing external binary (`PATH=""`) preserves clear exit 2 unsupported flag error
        let r_no_path = run_command("PATH=\"\" rg --pcre2 hello sample.txt", Some(&cwd), None)
            .await
            .unwrap();
        assert_eq!(r_no_path.exit_code, 2);
        assert!(r_no_path.stderr.contains("unsupported flag '--pcre2'"), "{}", r_no_path.stderr);

        // 6. Direct Windows System32 trap (`sort --gnu-only-flag` with no Git sort on PATH) never spawns System32\sort.exe
        assert!(exec::is_windows_inbox_trap(std::path::Path::new(
            r"C:\Windows\System32\sort.exe"
        )));
        assert!(exec::is_windows_inbox_trap(std::path::Path::new(
            r"C:\Windows\SysWOW64\find.exe"
        )));
        assert!(!exec::is_windows_inbox_trap(&bin_dir.join("sort.cmd")));

        // 7. Ephemeral CLI runner (`run_cli_command_with_root`) succeeds cleanly on single-shot rg without leaving watched root
        workspace_cache::global().unwatch_root(&base);
        let r_cli = run_cli_command_with_root("rg -c hello sample.txt", Some(&cwd), None, None)
            .await
            .unwrap();
        assert_eq!(r_cli.exit_code, 0);
        assert_eq!(r_cli.stdout.trim(), "2");

        let _ = fs::remove_dir_all(&base);
    }

    #[tokio::test]
    async fn param_expansion_and_quoted_whitespace_match_bash_semantics() {
        let base = std::env::temp_dir().join(format!("fastsh_param_ws_test_{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&base).unwrap();
        let cwd = base.to_string_lossy().into_owned();

        // 1. Core `${...}` forms from issue #32
        let r_basic = run_command("x=1; echo ${x}", Some(&cwd), None).await.unwrap();
        assert_eq!(r_basic.exit_code, 0);
        assert_eq!(r_basic.stdout.trim(), "1");
        assert!(!r_basic.used_external);

        let r_def = run_command("echo ${UNSET_VAR:-fallback}", Some(&cwd), None)
            .await
            .unwrap();
        assert_eq!(r_def.exit_code, 0);
        assert_eq!(r_def.stdout.trim(), "fallback");

        let r_len = run_command("x=abc; echo ${#x}", Some(&cwd), None).await.unwrap();
        assert_eq!(r_len.exit_code, 0);
        assert_eq!(r_len.stdout.trim(), "3");

        let r_suf = run_command("x=a.txt; echo ${x%.txt}", Some(&cwd), None)
            .await
            .unwrap();
        assert_eq!(r_suf.exit_code, 0);
        assert_eq!(r_suf.stdout.trim(), "a");

        // 2. Prefix/suffix shortest vs longest, assign default (`:=`), alternate (`:+`), error (`:?`), nested & arith
        let r_ops = run_command(
            "p=a/b/c.tar.gz; echo \"${p#*/}|${p##*/}|${p%.*}|${p%%.*}|${UNSET:=hi}|${UNSET}|${UNSET:+yes}\"",
            Some(&cwd),
            None,
        )
        .await
        .unwrap();
        assert_eq!(r_ops.exit_code, 0, "stderr: {}", r_ops.stderr);
        assert_eq!(r_ops.stdout.trim(), "b/c.tar.gz|c.tar.gz|a/b/c.tar|a/b/c|hi|hi|yes");

        let r_nested = run_command(
            "echo \"${A:-${B:-nested  ok}}:$(( ${C:-2} + 3 ))\"",
            Some(&cwd),
            None,
        )
        .await
        .unwrap();
        assert_eq!(r_nested.exit_code, 0, "stderr: {}", r_nested.stderr);
        assert_eq!(r_nested.stdout.trim(), "nested  ok:5");

        let r_cmd_def = run_command(
            "echo \"[${UNSET:-$(printf 'a  b')}]\" ${UNSET:-$(printf 'a  b')}",
            Some(&cwd),
            None,
        )
        .await
        .unwrap();
        assert_eq!(r_cmd_def.exit_code, 0, "stderr: {}", r_cmd_def.stderr);
        assert_eq!(r_cmd_def.stdout.trim(), "[a  b] a b");

        let r_utf8_len = run_command("u=\"a日本語\"; echo ${#u}", Some(&cwd), None)
            .await
            .unwrap();
        assert_eq!(r_utf8_len.exit_code, 0);
        assert_eq!(r_utf8_len.stdout.trim(), "4");

        let r_export = run_command(
            "x=\"one  two\"; export EX=\"$x  three\" && printenv EX",
            Some(&cwd),
            None,
        )
        .await
        .unwrap();
        assert_eq!(r_export.exit_code, 0, "stderr: {}", r_export.stderr);
        assert_eq!(r_export.stdout.trim(), "one  two  three");

        let r_err = run_command("echo ${MISSING:?boom}", Some(&cwd), None)
            .await
            .unwrap();
        assert_ne!(r_err.exit_code, 0);
        assert!(r_err.stderr.contains("boom"), "stderr: {}", r_err.stderr);

        // 3. Single quotes and backslash escapes stay literal; invalid/unsupported `${...}` fails loudly
        let r_lit = run_command("x=1; echo '${x}' \"\\${x}\"", Some(&cwd), None)
            .await
            .unwrap();
        assert_eq!(r_lit.exit_code, 0);
        assert_eq!(r_lit.stdout.trim(), "${x} ${x}");

        for bad_cmd in [
            "echo ${}",
            "echo ${unclosed",
            "echo ${!indirect}",
            "echo ${arr[0]}",
            "echo ${x/a/b}",
        ] {
            let err = run_command(bad_cmd, Some(&cwd), None).await.unwrap_err();
            assert!(
                err.to_string().contains("shell parse error"),
                "expected shell parse error for `{bad_cmd}`, got: {err}"
            );
        }

        // 4. Quoted `$var` and `$(...)` keep repeated spaces/tabs; unquoted `$var` still word-splits
        let r_qs = run_command("x=\"a  b\"; echo \"[$x]\" ${x}", Some(&cwd), None)
            .await
            .unwrap();
        assert_eq!(r_qs.exit_code, 0);
        assert_eq!(r_qs.stdout.trim(), "[a  b] a b");

        let r_assign_cmd = run_command(
            "x=$(printf '  a   b\\n\\n'); y=\"$x  c\"; echo \"[$x]|[$y]\"",
            Some(&cwd),
            None,
        )
        .await
        .unwrap();
        assert_eq!(r_assign_cmd.exit_code, 0, "stderr: {}", r_assign_cmd.stderr);
        assert_eq!(r_assign_cmd.stdout.trim(), "[  a   b]|[  a   b  c]");

        let r_sub_nested = run_command(
            "x=\"p  q\"; echo \"$(echo \"[$x]\")\"",
            Some(&cwd),
            None,
        )
        .await
        .unwrap();
        assert_eq!(r_sub_nested.exit_code, 0);
        assert_eq!(r_sub_nested.stdout.trim(), "[p  q]");

        // 5. Quoted variable redirection target keeps spaces cleanly outside `--root`, and is blocked inside `--root`
        let r_redir = run_command(
            "f=\"out  file.txt\"; echo \"hello  world\" > \"$f\" && cat \"$f\"",
            Some(&cwd),
            None,
        )
        .await
        .unwrap();
        assert_eq!(r_redir.exit_code, 0, "stderr: {}", r_redir.stderr);
        assert_eq!(r_redir.stdout.trim(), "hello  world");
        assert!(base.join("out  file.txt").is_file());

        let r_root_redir = run_command_with_root(
            "f=\"blocked.txt\"; echo hi > \"$f\"",
            Some(&cwd),
            None,
            Some(&base),
        )
        .await
        .unwrap();
        assert_eq!(r_root_redir.exit_code, 1);
        assert!(r_root_redir.stderr.contains("blocked by --root"));

        let _ = fs::remove_dir_all(&base);
    }

    #[tokio::test]
    async fn direct_external_fast_path_dispatch_cancel_timeout_and_not_found() {
        let base = std::env::temp_dir().join(format!(
            "fastsh_direct_ext_{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&base).unwrap();
        let cwd = base.to_string_lossy().to_string();

        exec::reset_direct_external_hits();
        let ok = run_command("where.exe cmd.exe", Some(&cwd), None)
            .await
            .unwrap();
        assert_eq!(ok.exit_code, 0, "stderr: {}", ok.stderr);
        assert!(ok.used_external);
        assert!(!ok.used_builtin);
        assert_eq!(exec::direct_external_hits(), 1);

        let missing = run_command("definitely_nonexistent_fastsh_cmd_xyz", Some(&cwd), None)
            .await
            .unwrap();
        assert_eq!(missing.exit_code, 127);
        assert!(missing.stderr.contains("command not found"));
        assert_eq!(exec::direct_external_hits(), 2);

        let cancel = CancelHandle::new();
        cancel.cancel();
        let cancelled = run_command_with_root_cancel(
            "where.exe cmd.exe",
            Some(&cwd),
            Some(0),
            None,
            Some(cancel),
        )
        .await
        .unwrap();
        assert_eq!(cancelled.exit_code, 124);
        assert!(!cancelled.timed_out);
        assert_eq!(exec::direct_external_hits(), 3);

        let zero_to = run_command("where.exe cmd.exe", Some(&cwd), Some(0))
            .await
            .unwrap();
        assert_eq!(zero_to.exit_code, 124);
        assert!(zero_to.timed_out);
        assert_eq!(exec::direct_external_hits(), 4);

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn readonly_external_dev_commands_are_fail_closed() {
        let os = |items: &[&str]| -> Vec<std::ffi::OsString> {
            items.iter().map(std::ffi::OsString::from).collect()
        };

        assert!(exec::is_readonly_external("rustc", &os(&["--print", "sysroot"])));
        assert!(exec::is_readonly_external("rustc.exe", &os(&["-vV"])));
        assert!(exec::is_readonly_external("cargo", &os(&["metadata", "--no-deps"])));
        assert!(exec::is_readonly_external("cargo", &os(&["metadata", "--locked"])));
        assert!(exec::is_readonly_external("cargo", &os(&["tree", "--locked"])));
        assert!(exec::is_readonly_external("cargo", &os(&["--locked", "tree"])));
        assert!(exec::is_readonly_external("cargo", &os(&["locate-project"])));
        assert!(exec::is_readonly_external("docker", &os(&["ps", "-a"])));
        assert!(exec::is_readonly_external("docker", &os(&["compose", "ps"])));
        assert!(exec::is_readonly_external("docker", &os(&["compose", "config"])));
        assert!(exec::is_readonly_external("gh", &os(&["pr", "view", "20"])));
        assert!(exec::is_readonly_external("kubectl", &os(&["get", "pods"])));
        assert!(exec::is_readonly_external("npm", &os(&["list", "--depth=0"])));
        assert!(exec::is_readonly_external("pip", &os(&["list"])));
        assert!(exec::is_readonly_external("uv", &os(&["pip", "list"])));
        assert!(exec::is_readonly_external("go", &os(&["version"])));
        assert!(exec::is_readonly_external("go", &os(&["env", "GOPATH"])));
        assert!(exec::is_readonly_external("dotnet", &os(&["--info"])));
        assert!(exec::is_readonly_external("sc", &os(&["query", "wuauserv"])));

        // Fail-closed: mutating commands and flag-value tricks must NOT be classified read-only.
        assert!(!exec::is_readonly_external("rustc", &os(&["main.rs"])));
        assert!(!exec::is_readonly_external("cargo", &os(&["build"])));
        assert!(!exec::is_readonly_external("cargo", &os(&["test"])));
        assert!(!exec::is_readonly_external("cargo", &os(&["metadata"])));
        assert!(!exec::is_readonly_external("cargo", &os(&["tree"])));
        assert!(!exec::is_readonly_external(
            "cargo",
            &os(&["--manifest-path", "metadata", "build"])
        ));
        assert!(!exec::is_readonly_external("docker", &os(&["run", "alpine"])));
        assert!(!exec::is_readonly_external(
            "docker",
            &os(&["compose", "config", "-o", "out.yml"])
        ));
        assert!(!exec::is_readonly_external("gh", &os(&["pr", "merge", "20"])));
        assert!(!exec::is_readonly_external("kubectl", &os(&["apply", "-f", "x.yaml"])));
        assert!(!exec::is_readonly_external("npm", &os(&["install"])));
        assert!(!exec::is_readonly_external("pip", &os(&["install", "pytest"])));
        assert!(!exec::is_readonly_external("uv", &os(&["sync"])));
        assert!(!exec::is_readonly_external("go", &os(&["build"])));
        assert!(!exec::is_readonly_external("go", &os(&["env", "-w", "GOPROXY=direct"])));
        assert!(!exec::is_readonly_external("go", &os(&["env", "-u", "GOPROXY"])));
        assert!(!exec::is_readonly_external("dotnet", &os(&["build"])));
    }

    #[tokio::test]
    async fn inprocess_capture_capped_at_max_pipe_bytes_intermediate_uncapped() {
        use std::io::Write as _;

        let base = std::env::temp_dir().join(format!("fastsh_cap_capture_{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&base).unwrap();
        let cap = crate::runner_win::MAX_PIPE_CAPTURE_BYTES;
        let big_len = 18 * 1024 * 1024 + 1;
        {
            let mut f = fs::File::create(base.join("big.txt")).unwrap();
            f.write_all(&vec![b'a'; big_len]).unwrap();
        }
        let cwd = base.to_string_lossy().into_owned();

        let direct = run_command("cat big.txt", Some(&cwd), None).await.unwrap();
        assert_eq!(direct.exit_code, 0, "stderr: {}", direct.stderr);
        assert_eq!(direct.stdout.len(), cap);
        assert!(direct.stdout.bytes().all(|b| b == b'a'));

        let deno = run_command("cat big.txt; echo END", Some(&cwd), None).await.unwrap();
        assert_eq!(deno.exit_code, 0, "stderr: {}", deno.stderr);
        assert_eq!(deno.stdout.len(), cap);
        assert!(deno.stdout.bytes().all(|b| b == b'a'));

        let piped = run_command("cat big.txt | wc -c", Some(&cwd), None).await.unwrap();
        assert_eq!(piped.exit_code, 0, "stderr: {}", piped.stderr);
        assert_eq!(piped.stdout.trim(), big_len.to_string());

        let _ = fs::remove_dir_all(&base);
    }

    #[tokio::test]
    async fn grep_dash_i_cache_redirect_coherence_nested_quotes_and_diff_crlf() {
        let base = std::env::temp_dir().join(format!(
            "fastsh-robustness-test-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&base).unwrap();
        fs::write(base.join("sample.txt"), "needle_old\n").unwrap();
        fs::write(base.join("lf.txt"), "a+b\n").unwrap();
        fs::write(base.join("crlf.txt"), "a + b\r\n").unwrap();
        let cwd = base.to_string_lossy().to_string();

        let r_grep = run_command("grep -rnI needle_old .", Some(&cwd), None)
            .await
            .unwrap();
        assert_eq!(r_grep.exit_code, 0, "stderr={}", r_grep.stderr);
        assert!(
            r_grep.stdout.contains("sample.txt"),
            "grep -I must keep filenames, got: {}",
            r_grep.stdout
        );

        let r_chain = run_command(
            "rg needle_old . && echo needle_new > sample.txt && rg needle_new .",
            Some(&cwd),
            None,
        )
        .await
        .unwrap();
        assert_eq!(r_chain.exit_code, 0, "stderr={}", r_chain.stderr);
        assert!(r_chain.stdout.contains("needle_new"));

        // Deno built-in output redirect still works cleanly through WordExecCommand.
        let r_pwd = run_command("pwd > pwd_out.txt && cat pwd_out.txt", Some(&cwd), None)
            .await
            .unwrap();
        assert_eq!(r_pwd.exit_code, 0, "stderr={}", r_pwd.stderr);
        assert!(r_pwd.stdout.to_ascii_lowercase().contains("fastsh-robustness-test-"));

        let r_nested = run_command(
            r#"echo "$(echo "don't")" $((1+1))"#,
            Some(&cwd),
            None,
        )
        .await
        .unwrap();
        assert_eq!(r_nested.exit_code, 0, "stderr={}", r_nested.stderr);
        assert_eq!(r_nested.stdout.trim(), "don't 2");

        // diff -b distinguishes "a+b" vs "a + b", while diff -w ignores all whitespace + CRLF
        let r_diff_b = run_command("diff -b lf.txt crlf.txt", Some(&cwd), None)
            .await
            .unwrap();
        assert_eq!(r_diff_b.exit_code, 1);
        let r_diff_w = run_command("diff -w lf.txt crlf.txt", Some(&cwd), None)
            .await
            .unwrap();
        assert_eq!(r_diff_w.exit_code, 0, "stderr={}", r_diff_w.stderr);

        // --strip-trailing-cr handles CRLF vs LF without ignoring internal spaces
        fs::write(base.join("same_crlf.txt"), "a+b\r\n").unwrap();
        let r_cr = run_command("diff --strip-trailing-cr lf.txt same_crlf.txt", Some(&cwd), None)
            .await
            .unwrap();
        assert_eq!(r_cr.exit_code, 0, "stderr={}", r_cr.stderr);

        let _ = fs::remove_dir_all(&base);
    }

    #[tokio::test]
    async fn agent_dx_rg_types_test_sed_arith_and_jq() {
        let base = std::env::temp_dir().join(format!(
            "fastsh-dx-test-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(base.join("target_dir")).unwrap();
        fs::write(base.join("app.ts"), "export const token = 1;\n").unwrap();
        fs::write(base.join("data.json"), "{\"token\": 1}\n").unwrap();
        fs::write(base.join("lines.txt"), "top\nSTART\na b a\nEND\nbottom\n").unwrap();
        fs::write(base.join("r1.txt"), "hello\n").unwrap();
        fs::write(base.join("r2.txt"), "world\n").unwrap();
        let cwd = base.to_string_lossy().to_string();

        // rg -t typescript and -T json
        let r_ts = run_command("rg -t typescript token .", Some(&cwd), None)
            .await
            .unwrap();
        assert_eq!(r_ts.exit_code, 0, "stderr={}", r_ts.stderr);
        assert!(r_ts.stdout.contains("app.ts"));
        assert!(!r_ts.stdout.contains("data.json"));

        let r_not_json = run_command("rg -T json token .", Some(&cwd), None)
            .await
            .unwrap();
        assert_eq!(r_not_json.exit_code, 0, "stderr={}", r_not_json.stderr);
        assert!(r_not_json.stdout.contains("app.ts"));
        assert!(!r_not_json.stdout.contains("data.json"));

        // Both `[` and `test` support ==, -r, -w without --root
        let r_test = run_command(
            "[ \"foo\" == \"foo\" ] && test \"foo\" == \"foo\" && test -r app.ts && test -w target_dir && echo ok",
            Some(&cwd),
            None,
        )
        .await
        .unwrap();
        assert_eq!(r_test.exit_code, 0, "stderr={}", r_test.stderr);
        assert_eq!(r_test.stdout.trim(), "ok");

        // NTFS junction detected by `[ -L ]` and `test -L` even under `--root` (must not dereference to target!)
        let junc_path = base.join("junc_dir");
        let target_dir = base.join("target_dir");
        let mk_ok = std::process::Command::new("cmd.exe")
            .args([
                "/c",
                "mklink",
                "/J",
                &junc_path.to_string_lossy(),
                &target_dir.to_string_lossy(),
            ])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
        if mk_ok {
            let r_junc = run_command_with_root(
                "[ -L junc_dir ] && test -L junc_dir && [ ! -L app.ts ] && echo junc_ok",
                Some(&cwd),
                None,
                Some(&base),
            )
            .await
            .unwrap();
            assert_eq!(r_junc.exit_code, 0, "stderr={}", r_junc.stderr);
            assert_eq!(r_junc.stdout.trim(), "junc_ok");
        }

        // sed regex range, mixed ranges (/START/,$ and 1,/END/), q, s/a/X/2, s/a/X/2g, invalid 1g2
        let r_sed_range = run_command("sed -n '/START/,/END/p' lines.txt", Some(&cwd), None)
            .await
            .unwrap();
        assert_eq!(r_sed_range.exit_code, 0, "stderr={}", r_sed_range.stderr);
        assert_eq!(r_sed_range.stdout.trim(), "START\na b a\nEND");

        let r_sed_eof = run_command("sed -n '/END/,$p' lines.txt", Some(&cwd), None)
            .await
            .unwrap();
        assert_eq!(r_sed_eof.exit_code, 0, "stderr={}", r_sed_eof.stderr);
        assert_eq!(r_sed_eof.stdout.trim(), "END\nbottom");

        let r_sed_mixed = run_command("sed -n '1,/START/p' lines.txt", Some(&cwd), None)
            .await
            .unwrap();
        assert_eq!(r_sed_mixed.exit_code, 0, "stderr={}", r_sed_mixed.stderr);
        assert_eq!(r_sed_mixed.stdout.trim(), "top\nSTART");

        let r_sed_q = run_command("sed '2q' lines.txt", Some(&cwd), None)
            .await
            .unwrap();
        assert_eq!(r_sed_q.exit_code, 0, "stderr={}", r_sed_q.stderr);
        assert_eq!(r_sed_q.stdout.trim(), "top\nSTART");

        let r_sed_nth = run_command("echo 'a b a c a' | sed 's/a/X/2'", Some(&cwd), None)
            .await
            .unwrap();
        assert_eq!(r_sed_nth.exit_code, 0, "stderr={}", r_sed_nth.stderr);
        assert_eq!(r_sed_nth.stdout.trim(), "a b X c a");

        let r_sed_nth_g = run_command("echo 'a b a c a' | sed 's/a/X/2g'", Some(&cwd), None)
            .await
            .unwrap();
        assert_eq!(r_sed_nth_g.exit_code, 0, "stderr={}", r_sed_nth_g.stderr);
        assert_eq!(r_sed_nth_g.stdout.trim(), "a b X c X");

        let r_sed_bad = run_command("echo a | sed 's/a/X/1g2'", Some(&cwd), None)
            .await
            .unwrap();
        assert_ne!(r_sed_bad.exit_code, 0);

        // $(( $? + 1 )) verified on both 0 and non-zero exit codes!
        let r_arith0 = run_command("true; echo $(( $? + 1 ))", Some(&cwd), None)
            .await
            .unwrap();
        assert_eq!(r_arith0.exit_code, 0, "stderr={}", r_arith0.stderr);
        assert_eq!(r_arith0.stdout.trim(), "1");

        let r_arith1 = run_command("false; echo $(( $? + 1 ))", Some(&cwd), None)
            .await
            .unwrap();
        assert_eq!(r_arith1.exit_code, 0, "stderr={}", r_arith1.stderr);
        assert_eq!(r_arith1.stdout.trim(), "2");

        let r_arith7 = run_command("(exit 7); echo $(( $? + 1 ))", Some(&cwd), None)
            .await
            .unwrap();
        assert_eq!(r_arith7.exit_code, 0, "stderr={}", r_arith7.stderr);
        assert_eq!(r_arith7.stdout.trim(), "8");

        // Lowercase var inside $(...) including nested $(...) while still rejecting PATH collision
        let r_sub = run_command("x=$(val=42; echo $val); echo $x", Some(&cwd), None)
            .await
            .unwrap();
        assert_eq!(r_sub.exit_code, 0, "stderr={}", r_sub.stderr);
        assert_eq!(r_sub.stdout.trim(), "42");

        let r_sub_nested = run_command(
            "echo $(a=1; echo $(b=2; echo $b)-$a)",
            Some(&cwd),
            None,
        )
        .await
        .unwrap();
        assert_eq!(r_sub_nested.exit_code, 0, "stderr={}", r_sub_nested.stderr);
        assert_eq!(r_sub_nested.stdout.trim(), "2-1");

        let r_sub_collide = run_command("echo $(path=1; echo $path)", Some(&cwd), None)
            .await
            .unwrap();
        assert_eq!(r_sub_collide.exit_code, 1);
        assert!(r_sub_collide.stderr.contains("collides with"), "{}", r_sub_collide.stderr);

        // jq if/then/elif/else/end, split/join, ascii_downcase/upcase, 0-arg & 1-arg first/last/any/all, -R/-Rs
        let r_jq = run_command(
            r#"echo '["A","B"]' | jq -r 'if (first | ascii_downcase) == "a" then join("-") else "no" end'"#,
            Some(&cwd),
            None,
        )
        .await
        .unwrap();
        assert_eq!(r_jq.exit_code, 0, "stderr={}", r_jq.stderr);
        assert_eq!(r_jq.stdout.trim(), "A-B");

        let r_jq_any = run_command(
            r#"echo '[false, true]' | jq -c '[any, all, any(. == true), all(. == true)]'"#,
            Some(&cwd),
            None,
        )
        .await
        .unwrap();
        assert_eq!(r_jq_any.exit_code, 0, "stderr={}", r_jq_any.stderr);
        assert_eq!(r_jq_any.stdout.trim(), "[true,false,true,false]");

        let r_jq_raw = run_command(
            r#"echo 'a,b,c' | jq -R -c 'split(",") | last | ascii_upcase'"#,
            Some(&cwd),
            None,
        )
        .await
        .unwrap();
        assert_eq!(r_jq_raw.exit_code, 0, "stderr={}", r_jq_raw.stderr);
        assert_eq!(r_jq_raw.stdout.trim(), "\"C\"");

        let r_jq_rs = run_command(
            r#"jq -Rs -c 'split("\n") | length' r1.txt r2.txt"#,
            Some(&cwd),
            None,
        )
        .await
        .unwrap();
        assert_eq!(r_jq_rs.exit_code, 0, "stderr={}", r_jq_rs.stderr);
        assert_eq!(r_jq_rs.stdout.trim(), "3");

        let _ = fs::remove_dir_all(&base);
    }

    #[tokio::test]
    async fn rm_and_mv_refuse_dot_dotdot_empty_and_root_and_dot_globs_match_dotfiles() {
        let base = std::env::temp_dir().join(format!("fastsh-rm-dots-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(base.join("a").join("b")).unwrap();
        fs::create_dir_all(base.join("keep")).unwrap();
        fs::create_dir_all(base.join("c")).unwrap();
        fs::write(base.join("a").join("p.txt"), "parent\n").unwrap();
        fs::write(base.join("keep").join("k.txt"), "safe\n").unwrap();
        fs::write(base.join("c").join(".secret"), "dot\n").unwrap();
        fs::write(base.join("c").join("stay.txt"), "stay\n").unwrap();
        let cwd_root = base.to_string_lossy().to_string();
        let cwd_b = base.join("a").join("b").to_string_lossy().to_string();
        let cwd_c = base.join("c").to_string_lossy().to_string();

        // Case 1 (Issue #43): rm -rf .. / . / ./ / sub/.. / empty / drive root must all refuse and keep parent intact
        for cmd in [
            "rm -rf ..",
            "rm -rf .",
            "rm -rf ../",
            "rm -rf ./",
            "rm -rf ../b/..",
        ] {
            let r = run_command(cmd, Some(&cwd_b), None).await.unwrap();
            assert_eq!(r.exit_code, 1, "{cmd}: stdout={} stderr={}", r.stdout, r.stderr);
            assert!(
                r.stderr.contains("refusing to remove '.' or '..' directory"),
                "{cmd}: stderr={}",
                r.stderr
            );
        }
        assert!(base.join("a").join("p.txt").is_file(), "parent file must survive rm -rf ..");
        assert!(base.join("a").join("b").is_dir(), "cwd must survive rm -rf .");

        // Under --root, parent inside root is also protected against `rm -rf ..`
        let r_rooted = run_command_with_root("rm -rf ..", Some(&cwd_b), None, Some(&base))
            .await
            .unwrap();
        assert_eq!(r_rooted.exit_code, 1);
        assert!(r_rooted.stderr.contains("refusing to remove '.' or '..' directory"));
        assert!(base.join("a").join("p.txt").is_file());

        // Empty operand must never resolve to cwd and delete it
        let r_empty_f = run_command("rm -rf ''", Some(&cwd_b), None).await.unwrap();
        assert_eq!(r_empty_f.exit_code, 0, "stderr={}", r_empty_f.stderr);
        assert!(base.join("a").join("b").is_dir());
        let r_empty = run_command("rm ''", Some(&cwd_b), None).await.unwrap();
        assert_eq!(r_empty.exit_code, 1);

        // Drive root refusal even without --root
        let r_drive = run_command("rm -rf C:/", Some(&cwd_b), None).await.unwrap();
        assert_eq!(r_drive.exit_code, 1);
        assert!(r_drive.stderr.contains("refusing to remove root directory"));

        // Sibling `mv` also refuses `.` and `..`
        let r_mv = run_command("mv .. keep", Some(&cwd_b), None).await.unwrap();
        assert_eq!(r_mv.exit_code, 1);
        assert!(r_mv.stderr.contains("refusing to move '.' or '..' directory"));

        // Dotfile glob `.s*` matches `.secret`, while `*` still hides dotfiles
        let r_glob_dot = run_command("echo .s*", Some(&cwd_c), None).await.unwrap();
        assert_eq!(r_glob_dot.exit_code, 0, "stderr={}", r_glob_dot.stderr);
        assert_eq!(r_glob_dot.stdout.trim(), ".secret");
        let r_glob_star = run_command("echo *", Some(&cwd_c), None).await.unwrap();
        assert_eq!(r_glob_star.stdout.trim(), "stay.txt");

        // Case 2 (Issue #43): `rm -rf .*` removes `.secret`, refuses `.` and `..` (exit 1), keeps stay.txt & parent keep/k.txt
        let r_dotstar = run_command("rm -rf .*", Some(&cwd_c), None).await.unwrap();
        assert_eq!(r_dotstar.exit_code, 1, "stderr={}", r_dotstar.stderr);
        assert!(
            r_dotstar.stderr.contains("refusing to remove '.' or '..' directory"),
            "stderr={}",
            r_dotstar.stderr
        );
        assert!(!base.join("c").join(".secret").exists(), ".secret should be removed by rm -rf .*");
        assert!(base.join("c").join("stay.txt").is_file(), "non-dotfile must remain");
        assert!(base.join("keep").join("k.txt").is_file(), "parent sibling must survive rm -rf .*");

        // And in an empty directory, `rm -rf .*` deletes nothing and exits 1
        let empty_dir = base.join("empty");
        fs::create_dir_all(&empty_dir).unwrap();
        let cwd_empty = empty_dir.to_string_lossy().to_string();
        let r_empty_dot = run_command("rm -rf .*", Some(&cwd_empty), None).await.unwrap();
        assert_eq!(r_empty_dot.exit_code, 1);
        assert!(empty_dir.is_dir());
        assert!(base.join("keep").join("k.txt").is_file());
        let _ = cwd_root;
        let _ = fs::remove_dir_all(&base);
    }

    #[tokio::test]
    async fn background_async_jobs_reap_after_foreground_finishes() {
        let cwd = std::env::temp_dir().to_string_lossy().to_string();

        // 1. Issue #44: external background child (`cmd & echo started`) returns quickly after foreground finishes
        let r_ext = run_command(
            r#"cmd /c "ping -n 30 127.0.0.1 >nul" & echo started"#,
            Some(&cwd),
            Some(5000),
        )
        .await
        .unwrap();
        assert_eq!(r_ext.exit_code, 0, "stderr={}", r_ext.stderr);
        assert!(!r_ext.timed_out);
        assert_eq!(r_ext.stdout.trim(), "started");
        assert!(r_ext.reaped_helpers >= 1, "reaped={}", r_ext.reaped_helpers);
        assert!(
            r_ext.hint.as_deref().unwrap_or("").contains("session(action=\"start\")"),
            "hint={:?}",
            r_ext.hint
        );
        assert!(r_ext.elapsed_ms < 2500, "elapsed={}ms", r_ext.elapsed_ms);

        // 2. Built-in background child (`sleep 30 & echo started`)
        let r_bi = run_command("sleep 30 & echo started", Some(&cwd), Some(5000))
            .await
            .unwrap();
        assert_eq!(r_bi.exit_code, 0, "stderr={}", r_bi.stderr);
        assert!(!r_bi.timed_out);
        assert_eq!(r_bi.stdout.trim(), "started");
        assert!(r_bi.reaped_helpers >= 1);
        assert!(r_bi.elapsed_ms < 2000, "elapsed={}ms", r_bi.elapsed_ms);

        // 3. Short parallel jobs finish cleanly inside the 150ms grace with zero reaping or hint
        let r_par = run_command("echo a & echo b & echo c", Some(&cwd), Some(5000))
            .await
            .unwrap();
        assert_eq!(r_par.exit_code, 0, "stderr={}", r_par.stderr);
        assert!(!r_par.timed_out);
        assert_eq!(r_par.reaped_helpers, 0);
        assert!(r_par.hint.is_none(), "hint={:?}", r_par.hint);
        let mut lines: Vec<&str> = r_par.stdout.lines().map(|l| l.trim()).collect();
        lines.sort();
        assert_eq!(lines, vec!["a", "b", "c"]);

        // 4. Non-zero foreground exits preserve exit code and still reap external background children
        let r_false = run_command("sleep 30 & false", Some(&cwd), Some(5000))
            .await
            .unwrap();
        assert_eq!(r_false.exit_code, 1);
        assert!(!r_false.timed_out);
        assert!(r_false.elapsed_ms < 2000, "elapsed={}ms", r_false.elapsed_ms);

        let r_exit_fast = run_command(
            r#"cmd /c "ping -n 30 127.0.0.1 >nul" & exit 7"#,
            Some(&cwd),
            Some(5000),
        )
        .await
        .unwrap();
        assert_eq!(r_exit_fast.exit_code, 7, "stderr={}", r_exit_fast.stderr);
        assert!(!r_exit_fast.timed_out);
        assert!(r_exit_fast.elapsed_ms < 2500, "elapsed={}ms", r_exit_fast.elapsed_ms);

        let r_exit = run_command(
            r#"cmd /c "ping -n 30 127.0.0.1 >nul" & sleep 0.1; exit 7"#,
            Some(&cwd),
            Some(5000),
        )
        .await
        .unwrap();
        assert_eq!(r_exit.exit_code, 7, "stderr={}", r_exit.stderr);
        assert!(!r_exit.timed_out);
        assert!(r_exit.reaped_helpers >= 1, "reaped={}", r_exit.reaped_helpers);
        assert!(r_exit.elapsed_ms < 2500, "elapsed={}ms", r_exit.elapsed_ms);

        let r_errexit = run_command(
            r#"set -e; cmd /c "ping -n 30 127.0.0.1 >nul" & sleep 0.1; false; echo never"#,
            Some(&cwd),
            Some(5000),
        )
        .await
        .unwrap();
        assert_eq!(r_errexit.exit_code, 1, "stderr={}", r_errexit.stderr);
        assert!(!r_errexit.timed_out);
        assert!(r_errexit.stdout.trim().is_empty(), "stdout={}", r_errexit.stdout);
        assert!(r_errexit.reaped_helpers >= 1, "reaped={}", r_errexit.reaped_helpers);
        assert!(r_errexit.elapsed_ms < 2500, "elapsed={}ms", r_errexit.elapsed_ms);

        // 5. Subshell `(exit 7)` does NOT trigger top-level foreground exit prematurely
        let r_subexit = run_command("sleep 30 & (exit 7); echo after", Some(&cwd), Some(5000))
            .await
            .unwrap();
        assert_eq!(r_subexit.exit_code, 0, "stderr={}", r_subexit.stderr);
        assert!(!r_subexit.timed_out);
        assert_eq!(r_subexit.stdout.trim(), "after");
        assert!(r_subexit.reaped_helpers >= 1);

        // 6. Trailing `&` with no foreground command and subshell-yielded `&`
        let r_trail = run_command("sleep 30 &", Some(&cwd), Some(5000))
            .await
            .unwrap();
        assert_eq!(r_trail.exit_code, 0);
        assert!(!r_trail.timed_out);
        assert!(r_trail.reaped_helpers >= 1);
        assert!(r_trail.elapsed_ms < 2000, "elapsed={}ms", r_trail.elapsed_ms);

        let r_sub = run_command("(sleep 30 & echo sub) && echo outer", Some(&cwd), Some(5000))
            .await
            .unwrap();
        assert_eq!(r_sub.exit_code, 0, "stderr={}", r_sub.stderr);
        assert!(!r_sub.timed_out);
        assert_eq!(r_sub.stdout.replace("\r\n", "\n").trim(), "sub\nouter");
        assert!(r_sub.reaped_helpers >= 1);

        // 7. Genuine foreground timeout still reports timed_out=true and exit_code=124
        let r_to = run_command("sleep 30 & sleep 30", Some(&cwd), Some(300))
            .await
            .unwrap();
        assert_eq!(r_to.exit_code, 124);
        assert!(r_to.timed_out);
    }

    #[tokio::test]
    async fn shell_complexity_guard_blocks_stack_overflow_vectors_without_false_positives() {
        use super::preprocess::{
            preprocess_arithmetic, preprocess_param_expansions, MAX_SHELL_BOOL_CHAIN,
            MAX_SHELL_NEST_DEPTH, MAX_SHELL_PIPE_CHAIN,
        };

        // 1. Exact boundaries succeed cleanly even on a tight 1 MiB debug stack (wide ARM64 2 MiB margin)
        let ok_and = format!("{}true", "true && ".repeat(MAX_SHELL_BOOL_CHAIN));
        let ok_sub = format!(
            "{}echo nested_ok{}",
            "(".repeat(MAX_SHELL_NEST_DEPTH),
            ")".repeat(MAX_SHELL_NEST_DEPTH)
        );
        std::thread::Builder::new()
            .name("shell_tight_stack".into())
            .stack_size(1024 * 1024)
            .spawn(move || {
                let rt = tokio::runtime::Builder::new_multi_thread()
                    .worker_threads(1)
                    .thread_stack_size(1024 * 1024)
                    .enable_all()
                    .build()
                    .unwrap();
                rt.block_on(async move {
                    let r_ok_and = run_command(&ok_and, None, Some(10_000)).await.unwrap();
                    assert_eq!(r_ok_and.exit_code, 0, "stderr={}", r_ok_and.stderr);

                    let r_ok_sub = run_command(&ok_sub, None, Some(10_000)).await.unwrap();
                    assert_eq!(r_ok_sub.exit_code, 0, "stderr={}", r_ok_sub.stderr);
                    assert_eq!(r_ok_sub.stdout.trim(), "nested_ok");
                });
            })
            .unwrap()
            .join()
            .unwrap();

        // 2. Reported issue #50 vectors + unreported sibling vectors reject with `shell parse error`
        let over_and = format!("{}true", "true && ".repeat(MAX_SHELL_BOOL_CHAIN + 1));
        let issue50_and = format!("{}true", "true && ".repeat(300));
        let over_or = format!("{}true", "false || ".repeat(MAX_SHELL_BOOL_CHAIN + 1));
        let over_pipe = format!("{}true", "true | ".repeat(MAX_SHELL_PIPE_CHAIN + 1));
        let issue50_sub = format!("{}echo x{}", "(".repeat(150), ")".repeat(150));
        let over_sub = format!(
            "{}echo x{}",
            "(".repeat(MAX_SHELL_NEST_DEPTH + 1),
            ")".repeat(MAX_SHELL_NEST_DEPTH + 1)
        );
        let cmdsubst_deep = format!("echo {}echo x{}", "$(".repeat(500), ")".repeat(500));
        let arith_deep = format!("echo {}1{}", "$((".repeat(5000), "))".repeat(5000));
        let brace_deep = format!("echo {}b{}", "{a,".repeat(1200), "}".repeat(1200));
        let param_deep = format!("echo {}x{}", "${a:-".repeat(1500), "}".repeat(1500));
        let backtick_and = format!("echo `{}true`", "true && ".repeat(MAX_SHELL_BOOL_CHAIN + 5));
        // Combined nesting + boolean chain (must not reset boolean budget inside subshells)
        let combo_half = (MAX_SHELL_BOOL_CHAIN / 2) + 5;
        let combo = format!(
            "{}({}true)",
            "true && ".repeat(combo_half),
            "true && ".repeat(combo_half)
        );

        for (label, bad_cmd) in [
            ("over_and", &over_and),
            ("issue50_and_300", &issue50_and),
            ("over_or", &over_or),
            ("over_pipe", &over_pipe),
            ("over_sub", &over_sub),
            ("issue50_sub_150", &issue50_sub),
            ("cmdsubst_500", &cmdsubst_deep),
            ("arith_5000", &arith_deep),
            ("brace_1200", &brace_deep),
            ("param_1500", &param_deep),
            ("backtick_and", &backtick_and),
            ("combo_nest_bool", &combo),
        ] {
            let err = run_command(bad_cmd, None, Some(5_000))
                .await
                .expect_err(&format!("expected shell parse error for {label}"));
            assert!(
                err.to_string().contains("shell parse error"),
                "{label}: unexpected error: {err}"
            );
        }

        // Direct preprocessor entrypoints also fail closed without overflowing
        let direct_arith = format!("echo {}1{}", "$((".repeat(500), "))".repeat(500));
        assert!(preprocess_arithmetic(&direct_arith).is_err());
        let direct_param = format!(
            "echo \"{}echo ${{x}}{}\"",
            "$(".repeat(500),
            ")".repeat(500)
        );
        // Should return cleanly (either Ok or Err, never stack overflow)
        let _ = preprocess_param_expansions(&direct_param);

        // 3. No false positives on valid wide/quoted/sequential commands
        let many_semis = format!("{}echo seq_ok", "true; ".repeat(300));
        let r_semi = run_command(&many_semis, None, Some(10_000)).await.unwrap();
        assert_eq!(r_semi.exit_code, 0, "stderr={}", r_semi.stderr);
        assert_eq!(r_semi.stdout.trim(), "seq_ok");

        let many_lines = format!("{}echo lines_ok", "true && true\n".repeat(200));
        let r_lines = run_command(&many_lines, None, Some(10_000)).await.unwrap();
        assert_eq!(r_lines.exit_code, 0, "stderr={}", r_lines.stderr);
        assert_eq!(r_lines.stdout.trim(), "lines_ok");

        let quoted_pipes = format!("echo '{}'", vec!["a"; 300].join("|"));
        let r_qp = run_command(&quoted_pipes, None, Some(5_000)).await.unwrap();
        assert_eq!(r_qp.exit_code, 0, "stderr={}", r_qp.stderr);

        let dquoted_and = format!("echo \"{}\"", vec!["a"; 300].join(" && "));
        let r_dq = run_command(&dquoted_and, None, Some(5_000)).await.unwrap();
        assert_eq!(r_dq.exit_code, 0, "stderr={}", r_dq.stderr);

        let many_params = format!("echo {}", vec!["${a:-x}"; 200].join(" "));
        let r_mp = run_command(&many_params, None, Some(10_000)).await.unwrap();
        assert_eq!(r_mp.exit_code, 0, "stderr={}", r_mp.stderr);

        let arith_ops = run_command("echo $(( (1 | 2) && (3 | 4) ))", None, Some(5_000))
            .await
            .unwrap();
        assert_eq!(arith_ops.exit_code, 0, "stderr={}", arith_ops.stderr);
        assert_eq!(arith_ops.stdout.trim(), "1");
    }

    #[tokio::test]
    async fn mv_cp_dir_target_safety_and_root_guard() {
        let dir = std::env::temp_dir().join(format!(
            "fastsh_mv_cp_dir_target_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("existing")).unwrap();
        std::fs::write(dir.join("a.txt"), "alpha\n").unwrap();
        std::fs::write(dir.join("b.txt"), "beta\n").unwrap();
        std::fs::write(dir.join("plain_file"), "keep_me\n").unwrap();

        let cwd_s = dir.to_string_lossy().to_string();

        // Trailing slash / backslash / trailing-space / dot into missing dir must fail with ZERO data loss.
        for cmd in [
            "mv a.txt missing/",
            "mv a.txt 'missing\\'",
            "mv a.txt 'missing/ '",
            "mv a.txt missing/.",
            "mv a.txt plain_file/",
            "cp a.txt missing/",
            "cp '' out.txt",
            "mv '' out.txt",
        ] {
            let r = run_command_with_root(cmd, Some(&cwd_s), Some(5_000), Some(&dir))
                .await
                .unwrap();
            assert_ne!(r.exit_code, 0, "expected non-zero for `{cmd}`");
            assert_eq!(std::fs::read_to_string(dir.join("a.txt")).unwrap(), "alpha\n");
            assert!(!dir.join("missing").exists(), "`{cmd}` must not create `missing`");
            assert_eq!(
                std::fs::read_to_string(dir.join("plain_file")).unwrap(),
                "keep_me\n"
            );
        }

        // Missing source error must take precedence over non-existent dir target.
        let r_missing = run_command_with_root(
            "mv nonexistent.txt missing/",
            Some(&cwd_s),
            Some(5_000),
            Some(&dir),
        )
        .await
        .unwrap();
        assert_ne!(r_missing.exit_code, 0);
        assert!(
            !r_missing.stderr.to_ascii_lowercase().contains("not a directory"),
            "missing source should report missing source first, got: {}",
            r_missing.stderr
        );

        // Moving into an existing directory with trailing slash moves inside it.
        let r_ok = run_command_with_root("mv a.txt existing/", Some(&cwd_s), Some(5_000), Some(&dir))
            .await
            .unwrap();
        assert_eq!(r_ok.exit_code, 0, "stderr={}", r_ok.stderr);
        assert!(!dir.join("a.txt").exists());
        assert_eq!(
            std::fs::read_to_string(dir.join("existing").join("a.txt")).unwrap(),
            "alpha\n"
        );

        // Moving the `--root` directory itself must be blocked.
        let r_root = run_command_with_root("mv . moved_root", Some(&cwd_s), Some(5_000), Some(&dir))
            .await
            .unwrap();
        assert_ne!(r_root.exit_code, 0, "mv of --root itself must fail");
        assert!(dir.exists());

        // `xargs -I{} mv {} archive/` when archive/ does not exist must not swallow files.
        let r_xargs = run_command_with_root(
            "printf 'b.txt\\n' | xargs -I{} mv {} archive/",
            Some(&cwd_s),
            Some(5_000),
            Some(&dir),
        )
        .await
        .unwrap();
        assert_ne!(r_xargs.exit_code, 0);
        assert_eq!(std::fs::read_to_string(dir.join("b.txt")).unwrap(), "beta\n");
        assert!(!dir.join("archive").exists());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn leading_spaces_padded_cwd_and_win32_dot_space_guards() {
        let dir = std::env::temp_dir().join(format!(
            "fastsh_leading_space_dot_{}",
            std::process::id()
        ));
        let sub = dir.join("sub");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&sub).unwrap();
        std::fs::write(dir.join(" lead.txt"), "leading_ok\n").unwrap();
        std::fs::write(dir.join("real"), "keep_real\n").unwrap();

        let cwd_s = dir.to_string_lossy().to_string();

        // Leading space file is readable via built-ins without stripping the leading space.
        let r_cat = run_command_with_root("cat ' lead.txt'", Some(&cwd_s), Some(5_000), Some(&dir))
            .await
            .unwrap();
        assert_eq!(r_cat.exit_code, 0, "stderr={}", r_cat.stderr);
        assert_eq!(r_cat.stdout, "leading_ok\n");

        // Padded `cwd` parameter under `--root` trims cleanly and succeeds.
        let padded_sub = format!("  {}  ", sub.to_string_lossy());
        let r_cwd = run_command_with_root("pwd", Some(&padded_sub), Some(5_000), Some(&dir))
            .await
            .unwrap();
        assert_eq!(r_cwd.exit_code, 0, "stderr={}", r_cwd.stderr);
        assert!(r_cwd.stdout.to_ascii_lowercase().contains("sub"));

        // Win32 trailing dot / space targets must NOT alias `real`.
        for cmd in ["rm 'real.'", "rm 'real '", "mv ' lead.txt' 'real.'", "mkdir 'bad.'"] {
            let r = run_command_with_root(cmd, Some(&cwd_s), Some(5_000), Some(&dir))
                .await
                .unwrap();
            assert_ne!(r.exit_code, 0, "expected error for `{cmd}`");
            assert_eq!(std::fs::read_to_string(dir.join("real")).unwrap(), "keep_real\n");
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn unicode_namespace_fence_and_display_prefix_parity() {
        let p_plain = std::path::Path::new(r"C:\RÉPO\src\lib.rs");
        let p_verb = std::path::Path::new(r"\\?\C:\répo\src\lib.rs");
        let p_root = std::path::Path::new(r"C:\répo");
        assert!(fence::paths_equal_ci(p_plain, p_verb));
        assert!(fence::path_starts_with_ci(p_plain, p_root));
        assert!(fence::path_starts_with_ci(p_verb, p_root));

        let disp = format_path_display(p_root, p_plain);
        assert_eq!(disp, "src/lib.rs");
        let disp_v = format_path_display(p_root, p_verb);
        assert_eq!(disp_v, "src/lib.rs");

        // External tree cold vs warm rg output parity.
        let dir = std::env::temp_dir().join(format!("fastsh_disp_parity_{}", std::process::id()));
        let cwd_dir = dir.join("work");
        let ext_dir = dir.join("ext_tree");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&cwd_dir).unwrap();
        std::fs::create_dir_all(ext_dir.join("pkg")).unwrap();
        std::fs::write(ext_dir.join("pkg").join("a.rs"), "fn needle_disp() {}\n").unwrap();

        let cwd_s = cwd_dir.to_string_lossy().to_string();
        let cmd = format!("rg needle_disp '{}'", ext_dir.to_string_lossy().replace('\\', "/"));
        let r1 = run_command(&cmd, Some(&cwd_s), Some(5_000)).await.unwrap();
        let r2 = run_command(&cmd, Some(&cwd_s), Some(5_000)).await.unwrap();
        assert_eq!(r1.exit_code, 0, "stderr={}", r1.stderr);
        assert_eq!(r1.stdout, r2.stdout, "cold vs warm display mismatch");
        assert!(r1.stdout.contains("pkg/a.rs:1:fn needle_disp() {}"));

        crate::workspace_cache::global().unwatch_root(&ext_dir);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn batch_fail_fast_after_any_and_case_insensitive_file_dep() {
        let batch = run_batch_with_opts(
            vec![
                BatchJob {
                    id: Some("a".into()),
                    cmd: "echo payload_from_a".into(),
                    cwd: None,
                    after: vec![],
                    after_any: vec![],
                    reserve_output_bytes: None,
                    timeout_ms: Some(5_000),
                },
                BatchJob {
                    id: Some("b".into()),
                    cmd: "cat \"$file_a\" && exit 1".into(),
                    cwd: None,
                    after: vec!["a".into()],
                    after_any: vec![],
                    reserve_output_bytes: None,
                    timeout_ms: Some(5_000),
                },
                BatchJob {
                    id: Some("c".into()),
                    cmd: "echo should_skip".into(),
                    cwd: None,
                    after: vec!["b".into()],
                    after_any: vec![],
                    reserve_output_bytes: None,
                    timeout_ms: Some(5_000),
                },
                BatchJob {
                    id: Some("cleanup".into()),
                    cmd: "echo cleanup_ran".into(),
                    cwd: None,
                    after: vec![],
                    after_any: vec!["b".into()],
                    reserve_output_bytes: None,
                    timeout_ms: Some(5_000),
                },
            ],
            None,
            None,
            true,
        )
        .await;
        let res = batch.results;

        assert_eq!(res.len(), 4);
        assert_eq!(res[0].as_ref().unwrap().exit_code, 0);
        let r1 = res[1].as_ref().unwrap();
        assert!(
            r1.stdout.contains("payload_from_a"),
            "case-insensitive $file_a failed: {r1:?}"
        );
        assert_eq!(r1.exit_code, 1);
        let r2_err = res[2].as_ref().unwrap_err();
        assert!(
            r2_err.contains("skipped: fail_fast aborted batch")
                || r2_err.contains("skipped: dependency 'b' failed"),
            "unexpected skipped err: {r2_err}"
        );
        let r3 = res[3].as_ref().unwrap();
        assert_eq!(r3.exit_code, 0, "after_any cleanup must run under fail_fast: {r3:?}");
        assert!(r3.stdout.contains("cleanup_ran"));
    }

    #[tokio::test]
    async fn wave2_msys_param_expansion_heredoc_braces_sed_awk_xargs_which() {
        let dir = std::env::temp_dir().join(format!("fastsh_wave2_shell_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let cwd_s = dir.to_string_lossy().to_string();

        // 1. MSYS literal-arg preservation & quoted option-value drive check
        assert_eq!(preprocess_command(r#"echo "/c/api/v1""#), r#"echo "/c/api/v1""#);
        assert_eq!(preprocess_command(r#"echo "/dev/null""#), r#"echo "/dev/null""#);
        assert_eq!(preprocess_command(r#"jq '/a/b'"#), r#"jq '/a/b'"#);
        assert_eq!(preprocess_command(r#"echo hi > /dev/null"#), r#"echo hi > NUL"#);
        assert_eq!(preprocess_command(r#"ls "${P:-/v/1}""#), r#"ls "${P:-/v/1}""#);
        if let Some(unused) = (b'm'..=b'z').find(|&b| {
            !std::path::Path::new(&format!("{}:\\", (b as char).to_ascii_uppercase())).exists()
        }) {
            let u = unused as char;
            let cmd = format!(r#"curl --route="/{u}/1/items""#);
            assert_eq!(preprocess_command(&cmd), cmd);
        }

        // 2. Parameter expansion quotes, braces, operators, and nested expansion
        let r_p1 = run_command(r#"echo "${UNSET:-"a}b"}""#, Some(&cwd_s), Some(5_000))
            .await
            .unwrap();
        assert_eq!(r_p1.exit_code, 0, "stderr={}", r_p1.stderr);
        assert_eq!(r_p1.stdout.trim(), "a}b");

        let r_p2 = run_command(
            r#"echo "${UNSET:-'first'; 'second'}""#,
            Some(&cwd_s),
            Some(5_000),
        )
        .await
        .unwrap();
        assert_eq!(r_p2.exit_code, 0, "stderr={}", r_p2.stderr);
        assert_eq!(r_p2.stdout.trim(), "'first'; 'second'");

        let r_p3 = run_command(r#"echo "${UNSET:-a | b}""#, Some(&cwd_s), Some(5_000))
            .await
            .unwrap();
        assert_eq!(r_p3.exit_code, 0, "stderr={}", r_p3.stderr);
        assert_eq!(r_p3.stdout.trim(), "a | b");

        // 3. Backtick escape parity, quoted/unquoted heredocs, BraceGroup vs BraceWord
        assert!(preprocess::validate_shell_complexity(r#"echo `echo a\\` && echo ok"#).is_ok());
        let bt_bypass = format!(r#"echo `echo a\\` && {}true"#, "true && ".repeat(70));
        assert!(
            preprocess::validate_shell_complexity(&bt_bypass).is_err(),
            "even-backslash backtick must close and catch trailing && chain"
        );

        let quoted_hd = format!("cat <<'EOF'\n{}\nEOF", "(".repeat(40));
        assert!(
            preprocess::validate_shell_complexity(&quoted_hd).is_ok(),
            "quoted heredoc body must not trip complexity guard"
        );

        let unquoted_hd_pipes = format!("cat <<EOF\n{}\nEOF", vec!["x"; 80].join(" | "));
        assert!(
            preprocess::validate_shell_complexity(&unquoted_hd_pipes).is_ok(),
            "literal pipes inside unquoted heredoc must not trip complexity guard"
        );

        let unquoted_hd_deep = format!("cat <<EOF\n{}echo hi{}\nEOF", "$( ".repeat(30), " )".repeat(30));
        assert!(
            preprocess::validate_shell_complexity(&unquoted_hd_deep).is_err(),
            "deeply nested expansions inside unquoted heredoc must still be rejected"
        );

        let deep_brace_groups = format!("{}echo hi; {}", "{ ".repeat(28), " }".repeat(28));
        assert!(preprocess::validate_shell_complexity(&deep_brace_groups).is_err());

        let wide_word_braces = format!("echo {}", "{a ".repeat(30));
        let r_wb = run_command(&wide_word_braces, Some(&cwd_s), Some(5_000))
            .await
            .unwrap();
        assert_eq!(r_wb.exit_code, 0, "stderr={}", r_wb.stderr);

        // 4. sed -i non-UTF-8 (GBK + UTF-16LE BOM) lossless encoding round-trip + .bak raw bytes
        let gbk_file = dir.join("gbk.txt");
        let gbk_orig: Vec<u8> = vec![0xC4, 0xE3, 0xBA, 0xC3, b' ', b'f', b'o', b'o', b'\n'];
        fs::write(&gbk_file, &gbk_orig).unwrap();
        let r_sed_gbk = run_command(
            r#"FASTSH_FALLBACK_ENCODING=gbk sed -i.bak "s/foo/bar/" gbk.txt"#,
            Some(&cwd_s),
            Some(5_000),
        )
        .await
        .unwrap();
        assert_eq!(r_sed_gbk.exit_code, 0, "stderr={}", r_sed_gbk.stderr);
        assert_eq!(
            fs::read(&gbk_file).unwrap(),
            vec![0xC4, 0xE3, 0xBA, 0xC3, b' ', b'b', b'a', b'r', b'\n'],
            "sed -i must re-encode GBK back to GBK"
        );
        assert_eq!(fs::read(dir.join("gbk.txt.bak")).unwrap(), gbk_orig);

        let utf16_file = dir.join("u16.txt");
        let mut u16_bytes = vec![0xFFu8, 0xFEu8];
        for u in "hello foo\n".encode_utf16() {
            u16_bytes.extend_from_slice(&u.to_le_bytes());
        }
        fs::write(&utf16_file, &u16_bytes).unwrap();
        let r_sed_u16 = run_command(r#"sed -i "s/foo/baz/" u16.txt"#, Some(&cwd_s), Some(5_000))
            .await
            .unwrap();
        assert_eq!(r_sed_u16.exit_code, 0, "stderr={}", r_sed_u16.stderr);
        let u16_after = fs::read(&utf16_file).unwrap();
        assert!(u16_after.starts_with(&[0xFF, 0xFE]), "UTF-16LE BOM lost");
        let mut u16_expected = vec![0xFFu8, 0xFEu8];
        for u in "hello baz\n".encode_utf16() {
            u16_expected.extend_from_slice(&u.to_le_bytes());
        }
        assert_eq!(u16_after, u16_expected);

        // 5. sed & awk `/` inside bracket classes `[...]`
        let r_sed_cls = run_command(
            r#"printf 'a/b\n' | sed 's/[a/b]/X/g'"#,
            Some(&cwd_s),
            Some(5_000),
        )
        .await
        .unwrap();
        assert_eq!(r_sed_cls.exit_code, 0, "stderr={}", r_sed_cls.stderr);
        assert_eq!(r_sed_cls.stdout, "XXX\n");

        let r_awk_cls = run_command(
            r#"printf 'a/b\ncd\n' | awk '/[a/b]/ {print}'"#,
            Some(&cwd_s),
            Some(5_000),
        )
        .await
        .unwrap();
        assert_eq!(r_awk_cls.exit_code, 0, "stderr={}", r_awk_cls.stderr);
        assert_eq!(r_awk_cls.stdout, "a/b\n");

        // 6. awk NR/FNR seeding + field shrink/regrow reuse
        let r_awk_nr = run_command(
            r#"printf 'a b c d e\nx y\n1 2 3 4 5 6\n' | awk -v NR=10 '{ print NR, NF, $2, $6 }'"#,
            Some(&cwd_s),
            Some(5_000),
        )
        .await
        .unwrap();
        assert_eq!(r_awk_nr.exit_code, 0, "stderr={}", r_awk_nr.stderr);
        assert_eq!(r_awk_nr.stdout, "11 5 b \n12 2 y \n13 6 2 6\n");

        // 7. xargs -t, -I default echo, -I command pos, -I "" reject, sleep via dispatch, which -a
        let r_x1 = run_command("printf 'one\\ntwo\\n' | xargs -t -I{}", Some(&cwd_s), Some(5_000))
            .await
            .unwrap();
        assert_eq!(r_x1.exit_code, 0, "stderr={}", r_x1.stderr);
        assert_eq!(r_x1.stdout, "one\ntwo\n");
        assert!(r_x1.stderr.contains("echo one"));

        let r_x_cmd = run_command("printf 'echo\\n' | xargs -I{} {} hello_cmd", Some(&cwd_s), Some(5_000))
            .await
            .unwrap();
        assert_eq!(r_x_cmd.exit_code, 0, "stderr={}", r_x_cmd.stderr);
        assert_eq!(r_x_cmd.stdout.trim(), "hello_cmd");

        let r_x_empty = run_command("printf 'a\\n' | xargs -I '' echo x", Some(&cwd_s), Some(5_000))
            .await
            .unwrap();
        assert_ne!(r_x_empty.exit_code, 0);

        let r_x_sleep = run_command("printf '0.01\\n0.01\\n' | xargs -P 2 -I{} sleep {}", Some(&cwd_s), Some(5_000))
            .await
            .unwrap();
        assert_eq!(r_x_sleep.exit_code, 0, "stderr={}", r_x_sleep.stderr);

        let r_which = run_command("which -a rg", Some(&cwd_s), Some(5_000))
            .await
            .unwrap();
        assert_eq!(r_which.exit_code, 0);
        assert!(r_which.stdout.contains("rg: fastsh built-in"));

        let _ = fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn unquoted_escaped_apostrophe_and_tab_work_across_contexts() {
        // Exact Issue #79 repro: `'a'\''b'` -> exact bytes `61 27 62` (`a'b`)
        let r1 = run_command("printf '%s' 'a'\\''b'", None, Some(5_000))
            .await
            .unwrap();
        assert_eq!(r1.exit_code, 0, "stderr={}", r1.stderr);
        assert_eq!(r1.stdout.as_bytes(), &[0x61, 0x27, 0x62]);

        // Control spelling `'a'"'"'b'` produces identical bytes
        let r_ctrl = run_command("printf '%s' 'a'\"'\"'b'", None, Some(5_000))
            .await
            .unwrap();
        assert_eq!(r_ctrl.exit_code, 0);
        assert_eq!(r_ctrl.stdout.as_bytes(), &[0x61, 0x27, 0x62]);

        // Standalone, consecutive, mid-word, and wrapped unquoted `\'`
        let cases = [
            ("printf '%s' \\'", "'"),
            ("printf '%s' it\\'s", "it's"),
            ("printf '%s' \\'hello\\'", "'hello'"),
            ("printf '%s' 'a'\\'\\''b'", "a''b"),
            ("printf '%s' ''\\'''", "'"),
            // Nested inside command substitution (unquoted and double-quoted)
            ("printf '%s' $(printf '%s' 'a'\\''b')", "a'b"),
            ("printf '%s' \"$(printf '%s' 'a'\\''b')\"", "a'b"),
            // Inside parameter expansion fallback
            ("printf '%s' ${FASTSH_UNSET_79:-'a'\\''b'}", "a'b"),
            // Inside sed single-quoted script
            ("printf \"it's\\n\" | sed 's/'\\''/_/g'", "it_s\n"),
            // Backslash-tab outside quotes
            ("printf '%s' a\\\tb", "a\tb"),
            // Double-quoted `\'` retains its backslash per POSIX §2.2.3 (fixing deno_task_shell's inverted mode check)
            ("printf '%s' \"a\\'b\"", "a\\'b"),
            ("printf '%s' \"a\\\\'b\"", "a\\'b"),
        ];
        for (cmd, expected) in cases {
            let res = run_command(cmd, None, Some(5_000)).await.unwrap();
            assert_eq!(res.exit_code, 0, "cmd={cmd:?} stderr={}", res.stderr);
            assert_eq!(res.stdout, expected, "cmd={cmd:?}");
        }

        // `\\'` (two backslashes before a single-quoted string) must NOT turn the opening quote into `\'`
        let r_dbl_bs = run_command("printf '%s' \\\\'hi'", None, Some(5_000))
            .await
            .unwrap();
        assert_eq!(r_dbl_bs.exit_code, 0, "stderr={}", r_dbl_bs.stderr);
        assert!(r_dbl_bs.stdout.ends_with("hi"), "stdout={:?}", r_dbl_bs.stdout);
    }

    #[tokio::test]
    async fn double_quoted_backslash_escapes_preserve_parens_and_tilde_issue95() {
        // Exact Issue #95 `echo` / `printf` repros and double-backslash collapsing
        let cases = [
            (r#"echo "drop\(close\(""#, "drop\\(close\\(\n"),
            (r#"echo "\(\)\~""#, "\\(\\)\\~\n"),
            (r#"printf '%s' "\~""#, "\\~"),
            (r#"printf '%s' "\~foo""#, "\\~foo"),
            (r#"printf '%s' "a\\(b\\)c\\~d""#, "a\\(b\\)c\\~d"),
            // Nested & compound contexts
            (
                r#"printf '%s' $(printf '%s' "drop\(close\)")"#,
                "drop\\(close\\)",
            ),
            (
                r#"printf '%s' "$(printf '%s' "drop\(close\)")""#,
                "drop\\(close\\)",
            ),
            (
                r#"printf '%s' "${FASTSH_UNSET_95:-a\(b\)c\~d}""#,
                "a\\(b\\)c\\~d",
            ),
            // Unquoted `\(`, `\)`, `\~` still strip their backslash per POSIX
            (r#"printf '%s' \( \) \~"#, "()~"),
            // Double-quoted POSIX specials (`\"`, `\$`, `` \` ``) still unescape
            (r#"printf '%s' "\"\$x\`""#, "\"$x`"),
            // `\\` collapses to one backslash, including before an escaped paren / tilde
            (r#"printf '%s' "a\\b""#, "a\\b"),
            (r#"printf '%s' "a\\\\b""#, "a\\\\b"),
            (r#"printf '%s' "a\\\(b""#, "a\\\\(b"),
            (r#"printf '%s' "a\\\~b""#, "a\\\\~b"),
            (r#"printf '%s' "a\\\\(b""#, "a\\\\(b"),
            (r#"printf '%s' "a\\\'b""#, "a\\\\'b"),
            // Backtick bodies inside double quotes are unquoted command lists
            (r#"printf '%s' "`printf '%s' \(`""#, "("),
            (r#"printf '%s' "`printf '%s' \)\~`""#, ")~"),
            (r#"printf '%s' "x`printf '%s' "a\(b"`y""#, "xa\\(by"),
        ];
        for (cmd, expected) in cases {
            let res = run_command(cmd, None, Some(5_000)).await.unwrap();
            assert_eq!(res.exit_code, 0, "cmd={cmd:?} stderr={}", res.stderr);
            assert_eq!(res.stdout, expected, "cmd={cmd:?}");
        }

        // Full ASCII non-special punctuation & letter sweep inside double quotes
        let sweep = "()[]{}+*?^.|/!@#%&-=:;,<>~'aAbBnNrRtT";
        for ch in sweep.chars() {
            let cmd = format!(r#"printf '%s' "\{ch}""#);
            let expected = format!(r#"\{ch}"#);
            let res = run_command(&cmd, None, Some(5_000)).await.unwrap();
            assert_eq!(res.exit_code, 0, "ch={ch:?} stderr={}", res.stderr);
            assert_eq!(res.stdout, expected, "ch={ch:?}");
        }

        // Real-world `rg` repro (both direct built-in fast path and piped LocalSet path)
        let dir = std::env::temp_dir().join(format!("fastsh_issue95_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let cwd_s = dir.to_string_lossy().to_string();
        fs::write(
            dir.join("sample.rs"),
            "fn drop() {}\nlet _ = drop(x);\nlet _ = close(y);\nother()\n",
        )
        .unwrap();

        let r_rg = run_command(
            r#"rg -n "fn drop|drop\(|close\(" sample.rs"#,
            Some(&cwd_s),
            Some(5_000),
        )
        .await
        .unwrap();
        assert_eq!(r_rg.exit_code, 0, "stderr={}", r_rg.stderr);
        assert!(r_rg.stdout.contains("1:fn drop() {}"), "stdout={:?}", r_rg.stdout);
        assert!(r_rg.stdout.contains("2:let _ = drop(x);"), "stdout={:?}", r_rg.stdout);
        assert!(r_rg.stdout.contains("3:let _ = close(y);"), "stdout={:?}", r_rg.stdout);
        assert!(!r_rg.stdout.contains("other()"), "stdout={:?}", r_rg.stdout);

        let r_pipe = run_command(
            r#"cat sample.rs | rg "fn drop|drop\(|close\(""#,
            Some(&cwd_s),
            Some(5_000),
        )
        .await
        .unwrap();
        assert_eq!(r_pipe.exit_code, 0, "stderr={}", r_pipe.stderr);
        assert!(r_pipe.stdout.contains("fn drop() {}"), "stdout={:?}", r_pipe.stdout);
        assert!(r_pipe.stdout.contains("let _ = drop(x);"), "stdout={:?}", r_pipe.stdout);
        assert!(r_pipe.stdout.contains("let _ = close(y);"), "stdout={:?}", r_pipe.stdout);
        assert!(!r_pipe.stdout.contains("other()"), "stdout={:?}", r_pipe.stdout);

        let _ = fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn sed_inplace_refuses_lossy_non_utf8_and_preserves_valid_encodings_issue82() {
        let dir = std::env::temp_dir().join(format!("fastsh_sed_enc82_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let cwd = dir.to_string_lossy().to_string();

        // 1. Non-UTF-8 Latin-1/CP1252 bytes (`caf\xe9\n`) under default env (when non-CP1252
        //    or forced `FASTSH_FALLBACK_ENCODING=none`) MUST refuse without corrupting disk or leaving `.bak`.
        let latin1_bytes = b"foo caf\xe9\n";
        let f_latin1 = dir.join("latin1.txt");
        fs::write(&f_latin1, latin1_bytes).unwrap();
        let mut none_env = std::collections::HashMap::new();
        none_env.insert(std::ffi::OsString::from("FASTSH_FALLBACK_ENCODING"), std::ffi::OsString::from("none"));
        let r_refuse = exec::run_command_with_root_env_and_files_cancel(
            "sed -i.bak 's/foo/bar/' latin1.txt",
            Some(&cwd),
            Some(5_000),
            None,
            Some(&none_env),
            Vec::new(),
            None,
        )
        .await
        .unwrap();
        assert_eq!(r_refuse.exit_code, 2, "stderr={}", r_refuse.stderr);
        assert!(
            r_refuse.stderr.contains("FASTSH_FALLBACK_ENCODING"),
            "stderr={}",
            r_refuse.stderr
        );
        assert_eq!(fs::read(&f_latin1).unwrap(), latin1_bytes, "file must remain untouched");
        assert!(!dir.join("latin1.txt.bak").exists(), "failed sed -i must not leave .bak");

        // 2. Explicit matching codepage (`windows-1252`) edits cleanly and preserves original bytes.
        let mut cp1252_env = std::collections::HashMap::new();
        cp1252_env.insert(
            std::ffi::OsString::from("FASTSH_FALLBACK_ENCODING"),
            std::ffi::OsString::from("windows-1252"),
        );
        let r_ok = exec::run_command_with_root_env_and_files_cancel(
            "sed -i 's/foo/bar/' latin1.txt",
            Some(&cwd),
            Some(5_000),
            None,
            Some(&cp1252_env),
            Vec::new(),
            None,
        )
        .await
        .unwrap();
        assert_eq!(r_ok.exit_code, 0, "stderr={}", r_ok.stderr);
        assert_eq!(fs::read(&f_latin1).unwrap(), b"bar caf\xe9\n");

        // 3. Explicit codepage editing with unmappable Unicode replacement MUST refuse (no `&#...;` corruption).
        let r_unmap = exec::run_command_with_root_env_and_files_cancel(
            "sed -i.bak 's/bar/\u{1F680}/' latin1.txt",
            Some(&cwd),
            Some(5_000),
            None,
            Some(&cp1252_env),
            Vec::new(),
            None,
        )
        .await
        .unwrap();
        assert_eq!(r_unmap.exit_code, 2, "stderr={}", r_unmap.stderr);
        assert_eq!(fs::read(&f_latin1).unwrap(), b"bar caf\xe9\n");
        assert!(!dir.join("latin1.txt.bak").exists());

        // 4. Wrong explicit encoding (`cp932` on invalid Shift_JIS bytes `0x81 0x01`) MUST refuse.
        let bad_sjis = b"hello \x81\xff world\n";
        let f_bad = dir.join("bad_sjis.txt");
        fs::write(&f_bad, bad_sjis).unwrap();
        let mut sjis_env = std::collections::HashMap::new();
        sjis_env.insert(std::ffi::OsString::from("FASTSH_FALLBACK_ENCODING"), std::ffi::OsString::from("cp932"));
        let r_wrong = exec::run_command_with_root_env_and_files_cancel(
            "sed -i 's/hello/hi/' bad_sjis.txt",
            Some(&cwd),
            Some(5_000),
            None,
            Some(&sjis_env),
            Vec::new(),
            None,
        )
        .await
        .unwrap();
        assert_eq!(r_wrong.exit_code, 2, "stderr={}", r_wrong.stderr);
        assert_eq!(fs::read(&f_bad).unwrap(), bad_sjis);

        // 5. Valid UTF-8 containing a literal U+FFFD (`EF BF BD`) MUST still be allowed.
        let f_fffd = dir.join("valid_fffd.txt");
        let valid_fffd = "foo \u{FFFD} end\n";
        fs::write(&f_fffd, valid_fffd.as_bytes()).unwrap();
        let r_fffd = run_command("sed -i 's/foo/bar/' valid_fffd.txt", Some(&cwd), Some(5_000))
            .await
            .unwrap();
        assert_eq!(r_fffd.exit_code, 0, "stderr={}", r_fffd.stderr);
        assert_eq!(fs::read_to_string(&f_fffd).unwrap(), "bar \u{FFFD} end\n");

        // 6. UTF-16LE with BOM round-trips cleanly.
        let f_u16 = dir.join("u16.txt");
        let mut u16_bytes = vec![0xFF, 0xFE];
        for u in "foo line\r\n".encode_utf16() {
            u16_bytes.extend_from_slice(&u.to_le_bytes());
        }
        fs::write(&f_u16, &u16_bytes).unwrap();
        let r_u16 = run_command("sed -i 's/foo/bar/' u16.txt", Some(&cwd), Some(5_000))
            .await
            .unwrap();
        assert_eq!(r_u16.exit_code, 0, "stderr={}", r_u16.stderr);
        let mut expected_u16 = vec![0xFF, 0xFE];
        for u in "bar line\r\n".encode_utf16() {
            expected_u16.extend_from_slice(&u.to_le_bytes());
        }
        assert_eq!(fs::read(&f_u16).unwrap(), expected_u16);

        let _ = fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn bare_assignment_command_sub_status_and_arith_isolation_issue83() {
        let cases = [
            ("x=$(false) && echo yes || echo no", "no"),
            ("x=$(exit 3); echo $?", "3"),
            ("x=$(true) && echo yes", "yes"),
            ("x=$(echo hi; exit 2); echo \"$x $?\"", "hi 2"),
            ("false; x=1; echo $?", "0"),
            ("echo $(false); echo $?", "0"),
            ("x=$(false)$(true); echo $?", "0"),
            ("x=$(true)$(false); echo $?", "1"),
            ("export x=$(false); echo $?", "0"),
            ("x=${FASTSH_UNSET_83:-$(false)}; echo $?", "1"),
            // Arithmetic expansion is not a user command substitution and must not clobber `$(false)`.
            ("x=$(false)$((1+1)); echo \"$x $?\"", "2 1"),
            // Nested scopes stay isolated.
            ("x=$(y=$(false); echo $?); echo \"$x $?\"", "1 0"),
        ];
        for (cmd, expected) in cases {
            let res = run_command(cmd, None, Some(5_000)).await.unwrap();
            assert_eq!(res.stdout.trim(), expected, "cmd={cmd} stderr={}", res.stderr);
        }
        // Failing arithmetic expansion still fails: constant at parse time, variable at runtime.
        assert!(run_command("x=$((1/0)); echo $?", None, Some(5_000)).await.is_err());
        let r_div0 = run_command("z=0; x=$((1/z)); echo $?", None, Some(5_000))
            .await
            .unwrap();
        assert_eq!(r_div0.stdout.trim(), "1", "stderr={}", r_div0.stderr);
    }

    #[tokio::test]
    async fn echo_printf_and_builtins_large_pipe_no_deadlock_and_outer_watchdog_issue86() {
        let payload = "a".repeat(65_536);
        let chunk = "a".repeat(3_000);
        for (cmd, expected) in [
            (format!("echo {payload} | wc -c"), "65537"),
            (format!("printf '%s' {payload} | wc -c"), "65536"),
            (format!("(echo {chunk}; echo {chunk}) | wc -c"), "6002"),
        ] {
            let t0 = Instant::now();
            let res = run_command(&cmd, None, Some(3_000)).await.unwrap();
            assert_eq!(res.exit_code, 0, "stderr={}", res.stderr);
            assert_eq!(res.stdout.trim(), expected);
            assert!(t0.elapsed() < Duration::from_millis(2_500));
        }

        let mut extra_env = std::collections::HashMap::new();
        extra_env.insert(std::ffi::OsString::from("FASTSH_BIG_86"), std::ffi::OsString::from("x".repeat(65_536)));
        let r_printenv = exec::run_command_with_root_env_and_files_cancel(
            "printenv | wc -c",
            None,
            Some(3_000),
            None,
            Some(&extra_env),
            Vec::new(),
            None,
        )
        .await
        .unwrap();
        assert_eq!(r_printenv.exit_code, 0, "stderr={}", r_printenv.stderr);
        assert!(r_printenv.stdout.trim().parse::<usize>().unwrap() >= 65_536);

        let r_param = exec::run_command_with_root_env_and_files_cancel(
            "printf '%s' \"${FASTSH_BIG_86:-fallback}\" | wc -c",
            None,
            Some(3_000),
            None,
            Some(&extra_env),
            Vec::new(),
            None,
        )
        .await
        .unwrap();
        assert_eq!(r_param.exit_code, 0);
        assert_eq!(r_param.stdout.trim(), "65536");

        let dir = std::env::temp_dir().join(format!("fastsh_issue86_pipe_{}", std::process::id()));
        let sub = dir.join("sub");
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&sub).unwrap();
        let dir_s = dir.to_string_lossy().to_string();

        let missing: String = (1..=1000)
            .map(|i| format!("missing_{i}"))
            .collect::<Vec<_>>()
            .join(" ");
        let r_rm = run_command(&format!("rm {missing} 2>&1 | wc -l"), Some(&dir_s), Some(3_000))
            .await
            .unwrap();
        assert_eq!(r_rm.exit_code, 0, "stderr={}", r_rm.stderr);
        assert_eq!(r_rm.stdout.trim(), "1000");

        let r_cd_dash = run_command("cd sub && cd - | wc -c", Some(&dir_s), Some(3_000))
            .await
            .unwrap();
        assert_eq!(r_cd_dash.exit_code, 0, "stderr={}", r_cd_dash.stderr);
        assert!(r_cd_dash.stdout.trim().parse::<usize>().unwrap() > 1);

        let pwd_seq = format!("({}) | wc -l", vec!["pwd"; 200].join("; "));
        let r_pwd = run_command(&pwd_seq, Some(&dir_s), Some(3_000)).await.unwrap();
        assert_eq!(r_pwd.exit_code, 0);
        assert_eq!(r_pwd.stdout.trim(), "200");

        let r_test = run_command("test -d sub && [ -d sub ] && echo ok", Some(&dir_s), Some(3_000))
            .await
            .unwrap();
        assert_eq!(r_test.exit_code, 0);
        assert_eq!(r_test.stdout.trim(), "ok");

        // Outer watchdog breaks a wedged LocalSet on both timeout and cancel.
        let gate_to = exec::install_test_localset_block_gate();
        let t_to = Instant::now();
        let r_to = run_command("__fastsh_block_localset; echo after", None, Some(400))
            .await
            .unwrap();
        exec::release_test_localset_block_gate(&gate_to);
        assert_eq!(r_to.exit_code, 124);
        assert!(r_to.timed_out);
        assert!(r_to.stderr.contains("watchdog fired"), "stderr={}", r_to.stderr);
        assert!(t_to.elapsed() < Duration::from_millis(2_500));

        let gate_cancel = exec::install_test_localset_block_gate();
        let cancel = CancelHandle::new();
        let cancel_trigger = cancel.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(120)).await;
            cancel_trigger.cancel();
        });
        let r_cancel = run_command_with_root_cancel(
            "__fastsh_block_localset; echo after",
            None,
            None,
            None,
            Some(cancel),
        )
        .await
        .unwrap();
        exec::release_test_localset_block_gate(&gate_cancel);
        tokio::time::sleep(Duration::from_millis(150)).await;
        assert_eq!(r_cancel.exit_code, 124);
        assert!(!r_cancel.timed_out);
        assert!(r_cancel.stderr.contains("watchdog fired"));

        let _ = fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn multiple_redirects_unified_table_security_and_state_pr84() {
        let dir = std::env::temp_dir().join(format!("fastsh_mr84_{}", std::process::id()));
        let sub = dir.join("sub");
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&sub).unwrap();
        fs::write(dir.join("in.txt"), "hello-in\n").unwrap();
        fs::write(dir.join("secret.txt"), "TOP_SECRET\n").unwrap();
        let cwd = dir.to_string_lossy().to_string();
        let sub_cwd = sub.to_string_lossy().to_string();

        // 1. Combined `>out 2>&1` and reverse order `2>&1 >out` (stderr stays on terminal).
        let r_comb = run_command("rm missing_mr_file >comb.txt 2>&1; echo ok >>comb.txt 2>&1", Some(&cwd), Some(5_000))
            .await
            .unwrap();
        assert_eq!(r_comb.exit_code, 0, "stderr={}", r_comb.stderr);
        let comb = fs::read_to_string(dir.join("comb.txt")).unwrap();
        assert!(comb.contains("missing_mr_file") && comb.contains("ok"), "comb={comb:?}");

        let r_rev = run_command("rm missing_mr_rev 2>&1 >rev_out.txt", Some(&cwd), Some(5_000))
            .await
            .unwrap();
        assert!(r_rev.stdout.contains("missing_mr_rev"), "2>&1 before >file must route stderr to stdout: stdout={:?} stderr={:?}", r_rev.stdout, r_rev.stderr);
        assert_eq!(fs::read_to_string(dir.join("rev_out.txt")).unwrap(), "");

        // 2. Split `>out 2>err` + `<in >out 2>&1` + `#hash.txt` target + trailing comment + subshell.
        let r_split = run_command("cat <in.txt >split_out.txt 2>split_err.txt # trailing comment", Some(&cwd), Some(5_000))
            .await
            .unwrap();
        assert_eq!(r_split.exit_code, 0, "stderr={}", r_split.stderr);
        assert_eq!(fs::read_to_string(dir.join("split_out.txt")).unwrap(), "hello-in\n");
        assert_eq!(fs::read_to_string(dir.join("split_err.txt")).unwrap(), "");

        let r_hash = run_command("echo hashed >\"#hash.txt\" 2>hash_err.txt", Some(&cwd), Some(5_000))
            .await
            .unwrap();
        assert_eq!(r_hash.exit_code, 0, "stderr={}", r_hash.stderr);
        assert_eq!(fs::read_to_string(dir.join("#hash.txt")).unwrap().trim(), "hashed");

        let r_sub = run_command("(echo a; rm nope_sub) >sub_both.txt 2>&1", Some(&cwd), Some(5_000))
            .await
            .unwrap();
        assert_ne!(r_sub.exit_code, 0);
        let sub_both = fs::read_to_string(dir.join("sub_both.txt")).unwrap();
        assert!(sub_both.contains("a") && sub_both.contains("nope_sub"), "sub_both={sub_both:?}");

        // 3. State preservation across ALL commands (`cd`, `export`, `exit`, `${VAR:=val}`, `$cmd`).
        let r_state = run_command(
            "cd sub >cd_out.txt 2>cd_err.txt && export MR_EXP=yes >exp_o.txt 2>exp_e.txt && echo \"${MR_SET:=kept}\" >set_o.txt 2>&1 && pwd && echo \"$MR_EXP:$MR_SET\"",
            Some(&cwd),
            Some(5_000),
        )
        .await
        .unwrap();
        assert_eq!(r_state.exit_code, 0, "stderr={}", r_state.stderr);
        assert!(r_state.stdout.contains("sub") && r_state.stdout.contains("yes:kept"), "stdout={:?}", r_state.stdout);

        let r_exit = run_command("exit 7 >ex_o.txt 2>ex_e.txt", Some(&cwd), Some(5_000))
            .await
            .unwrap();
        assert_eq!(r_exit.exit_code, 7, "stderr={}", r_exit.stderr);

        let r_dyn = run_command("c=cd; $c sub >dyn_o.txt 2>dyn_e.txt && pwd", Some(&cwd), Some(5_000))
            .await
            .unwrap();
        assert_eq!(r_dyn.exit_code, 0, "stderr={}", r_dyn.stderr);
        assert!(r_dyn.stdout.to_ascii_lowercase().contains("sub"), "stdout={:?}", r_dyn.stdout);

        // 4. Anti-injection check: unquoted redirect variable containing `-- echo PWNED` MUST NEVER execute `echo PWNED`.
        let r_inj = run_command(
            "TARGET='inj.txt -- echo PWNED'; cd sub >$TARGET 2>inj_err.txt",
            Some(&cwd),
            Some(5_000),
        )
        .await
        .unwrap();
        assert_eq!(r_inj.exit_code, 1, "expected ambiguous redirect error, stdout={:?} stderr={:?}", r_inj.stdout, r_inj.stderr);
        assert!(!r_inj.stdout.contains("PWNED"), "command injection occurred!");
        assert!(r_inj.stderr.contains("redirect path must be 1 argument"), "stderr={}", r_inj.stderr);

        // 5. Unsupported multi-redirect (`2>&-`) fails cleanly at parse time before creating any file.
        let err_u = run_command("echo nope >never_created.txt 2>&-", Some(&cwd), Some(5_000))
            .await
            .unwrap_err()
            .to_string();
        assert!(err_u.contains("unsupported redirection"), "{err_u}");
        assert!(!dir.join("never_created.txt").exists());

        // 6. `--root` fence: blocks outside targets AND blocks follow-on relative escape after wrapped cd.
        let r_root_esc = run_command_with_root(
            "echo hi >../escape_mr.txt 2>err_mr.txt",
            Some(&sub_cwd),
            Some(5_000),
            Some(&sub),
        )
        .await
        .unwrap();
        assert_eq!(r_root_esc.exit_code, 1);
        assert!(r_root_esc.stderr.contains("[blocked by --root"), "stderr={}", r_root_esc.stderr);
        assert!(!dir.join("escape_mr.txt").exists());

        let r_root_cd = run_command_with_root(
            "cd .. >o1.txt 2>e1.txt && cat <../secret.txt",
            Some(&sub_cwd),
            Some(5_000),
            Some(&sub),
        )
        .await
        .unwrap();
        assert_eq!(r_root_cd.exit_code, 1);
        assert!(r_root_cd.stderr.contains("[blocked by --root"), "stderr={}", r_root_cd.stderr);
        assert!(!r_root_cd.stdout.contains("TOP_SECRET"));

        // 7. Large pipe through `2>&1 >out | wc -c` does not deadlock above 4096 B.
        let big = "z".repeat(16_384);
        let r_pipe = run_command(&format!("echo {big} >big_out.txt 2>&1 | wc -c"), Some(&cwd), Some(3_000))
            .await
            .unwrap();
        assert_eq!(r_pipe.exit_code, 0, "stderr={}", r_pipe.stderr);
        assert_eq!(r_pipe.stdout.trim(), "0");
        assert_eq!(fs::read_to_string(dir.join("big_out.txt")).unwrap().len(), 16_385);

        let _ = fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn fd_max_results_and_actionable_hints_pr81() {
        let dir = std::env::temp_dir().join(format!("fastsh_fd_max_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        for name in ["a.txt", "b.txt", "c.txt", "d.txt"] {
            fs::write(dir.join(name), name).unwrap();
        }
        let cwd = dir.to_string_lossy().to_string();

        let r2 = run_command("fd -e txt --max-results 2 .", Some(&cwd), Some(5_000))
            .await
            .unwrap();
        assert_eq!(r2.exit_code, 0, "stderr={}", r2.stderr);
        assert_eq!(r2.stdout.lines().collect::<Vec<_>>(), vec!["a.txt", "b.txt"]);

        let r1 = run_command("fd -e txt -1 .", Some(&cwd), Some(5_000)).await.unwrap();
        assert_eq!(r1.stdout.lines().collect::<Vec<_>>(), vec!["a.txt"]);

        let r_ov1 = run_command("fd -e txt --max-results 3 -1 .", Some(&cwd), Some(5_000))
            .await
            .unwrap();
        assert_eq!(r_ov1.stdout.lines().collect::<Vec<_>>(), vec!["a.txt"]);

        let r_ov3 = run_command("fd -e txt -1 --max-results 3 .", Some(&cwd), Some(5_000))
            .await
            .unwrap();
        assert_eq!(r_ov3.stdout.lines().collect::<Vec<_>>(), vec!["a.txt", "b.txt", "c.txt"]);

        let r_zero = run_command("fd --max-results 0 .", Some(&cwd), Some(5_000))
            .await
            .unwrap();
        assert_eq!(r_zero.exit_code, 2);

        for bad in [
            "for d in a b; do echo $d; done",
            "while true; do echo x; done",
            "if true; then echo x; fi",
        ] {
            let err = run_command(bad, None, Some(5_000)).await.unwrap_err().to_string();
            assert!(err.contains("shell parse error:") && err.contains("run_batch"), "{err}");
        }

        let pos_err = run_command("echo ${2:-15}", None, Some(5_000))
            .await
            .unwrap_err()
            .to_string();
        assert!(pos_err.contains("positional parameters"), "{pos_err}");

        for cmdlet in ["Get-ChildItem .", "Expand-Archive a.zip"] {
            let ps = run_command(cmdlet, None, Some(5_000)).await.unwrap();
            assert_eq!(ps.exit_code, 127);
            assert!(ps.stderr.contains("command not found") && ps.stderr.contains("PowerShell cmdlet"), "{}", ps.stderr);
        }

        for plain in ["fastsh-nonexistent-tool-xyz", "test-runner"] {
            let res = run_command(plain, None, Some(5_000)).await.unwrap();
            assert_eq!(res.exit_code, 127);
            assert!(res.stderr.contains("command not found") && !res.stderr.contains("PowerShell cmdlet"), "{}", res.stderr);
        }

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn preprocess_preserves_regex_and_script_patterns_while_rewriting_paths() {
        // Pattern / script / program positions must keep drive-like and UNC-like tokens verbatim,
        // while file paths, -f/--file paths, redirect targets, and `echo` keep existing rewrites.
        assert_eq!(
            preprocess_command(r#"rg "s:\d+" C:\dir\f.txt"#),
            r#"rg "s:\d+" C:/dir/f.txt"#
        );
        assert_eq!(
            preprocess_command(r#"rg "s:\d+" "C:\My Dir\f.txt""#),
            r#"rg "s:\d+" "C:/My Dir/f.txt""#
        );
        assert_eq!(
            preprocess_command(r#"rg --regexp="x:\w+" C:\dir\f.txt"#),
            r#"rg --regexp="x:\w+" C:/dir/f.txt"#
        );
        assert_eq!(
            preprocess_command(r#"rg -e "s:\d+" -e "k:\s+" C:\dir\f.txt"#),
            r#"rg -e "s:\d+" -e "k:\s+" C:/dir/f.txt"#
        );
        assert_eq!(
            preprocess_command(r#"rg -ne"s:\d+" C:\dir\f.txt"#),
            r#"rg -ne"s:\d+" C:/dir/f.txt"#
        );
        assert_eq!(
            preprocess_command(r#"rg -E utf-8 "s:\d+" C:\dir\f.txt"#),
            r#"rg -E utf-8 "s:\d+" C:/dir/f.txt"#
        );
        assert_eq!(
            preprocess_command(r#"grep -E "s:\d+" C:\dir\f.txt"#),
            r#"grep -E "s:\d+" C:/dir/f.txt"#
        );
        assert_eq!(
            preprocess_command(r#"grep -nE "s:\d+" C:\dir\f.txt"#),
            r#"grep -nE "s:\d+" C:/dir/f.txt"#
        );
        assert_eq!(
            preprocess_command(r#"rg -- "s:\d+" C:\dir\f.txt"#),
            r#"rg -- "s:\d+" C:/dir/f.txt"#
        );
        let unc_out = preprocess_command(r#"rg "\\srv\share" \\srv\share\f.txt"#);
        assert!(
            !unc_out.contains("\"//srv"),
            "pattern must not be UNC-rewritten: {unc_out}"
        );
        assert!(
            unc_out.ends_with(" //srv/share/f.txt"),
            "file path must still be rewritten: {unc_out}"
        );
        assert_eq!(
            preprocess_command(r#"rg -f C:\pats.txt C:\dir\f.txt"#),
            r#"rg -f C:/pats.txt C:/dir/f.txt"#
        );
        assert_eq!(
            preprocess_command(r#"rg --file=C:\pats.txt C:\dir\f.txt"#),
            r#"rg --file=C:/pats.txt C:/dir/f.txt"#
        );
        assert_eq!(
            preprocess_command(r#"rg "s:\d+" > C:\out.txt"#),
            r#"rg "s:\d+" > C:/out.txt"#
        );
        assert_eq!(
            preprocess_command(r#"rg > C:\out.txt "s:\d+" C:\dir\f.txt"#),
            r#"rg > C:/out.txt "s:\d+" C:/dir/f.txt"#
        );
        assert_eq!(
            preprocess_command(r#"sed -E "s/key=s:\d+/hit/" C:\dir\f.txt"#),
            r#"sed -E "s/key=s:\d+/hit/" C:/dir/f.txt"#
        );
        assert_eq!(
            preprocess_command(r#"sed -i '' "s/key=s:\d+/hit/" C:\dir\f.txt"#),
            r#"sed -i '' "s/key=s:\d+/hit/" C:/dir/f.txt"#
        );
        assert_eq!(
            preprocess_command(r#"sed -i.bak "s/key=s:\d+/hit/" C:\dir\f.txt"#),
            r#"sed -i.bak "s/key=s:\d+/hit/" C:/dir/f.txt"#
        );
        assert_eq!(
            preprocess_command(r#"sed --expression="s/key=s:\d+/hit/" C:\dir\f.txt"#),
            r#"sed --expression="s/key=s:\d+/hit/" C:/dir/f.txt"#
        );
        assert_eq!(
            preprocess_command(r#"sed -ne"s/key=s:\d+/hit/p" C:\dir\f.txt"#),
            r#"sed -ne"s/key=s:\d+/hit/p" C:/dir/f.txt"#
        );
        assert_eq!(
            preprocess_command(r#"sed -f C:\script.sed C:\dir\f.txt"#),
            r#"sed -f C:/script.sed C:/dir/f.txt"#
        );
        assert_eq!(
            preprocess_command(r#"sed "s/k:\d+/x/" C:\dir\f.txt"#),
            r#"sed "s/k:\d+/x/" C:/dir/f.txt"#
        );
        assert_eq!(
            preprocess_command(r#"awk "/key=s:\d+/ {print}" C:\dir\f.txt"#),
            r#"awk "/key=s:\d+/ {print}" C:/dir/f.txt"#
        );
        assert_eq!(
            preprocess_command(r#"awk '/key=s:\d+/ {print}' C:\dir\f.txt"#),
            r#"awk '/key=s:\d+/ {print}' C:/dir/f.txt"#
        );
        assert_eq!(
            preprocess_command(r#"awk -f C:\prog.awk C:\dir\f.txt"#),
            r#"awk -f C:/prog.awk C:/dir/f.txt"#
        );
        assert_eq!(
            preprocess_command(r#"echo "it's F:\a\b""#),
            r#"echo "it's F:/a/b""#
        );

        // Unquoted `$(...)` occupying pattern / script / program positions must still advance
        // lex state so following file path arguments keep normal path rewriting.
        assert_eq!(
            preprocess_command(r#"rg $(cat pat.txt) C:\logs\a.log"#),
            r#"rg $(cat pat.txt) C:/logs/a.log"#
        );
        assert_eq!(
            preprocess_command(r#"rg -e$(cat p) C:\dir\f.txt"#),
            r#"rg -e$(cat p) C:/dir/f.txt"#
        );
        assert_eq!(
            preprocess_command(r#"rg --regexp=$(cat p) C:\dir\f.txt"#),
            r#"rg --regexp=$(cat p) C:/dir/f.txt"#
        );
        assert_eq!(
            preprocess_command(r#"grep -A$(echo 2) "s:\d" C:\dir\f.txt"#),
            r#"grep -A$(echo 2) "s:\d" C:/dir/f.txt"#
        );
        assert_eq!(
            preprocess_command(r#"grep -n $(echo foo) "C:\My Dir\f.txt""#),
            r#"grep -n $(echo foo) "C:/My Dir/f.txt""#
        );
        assert_eq!(
            preprocess_command(r#"sed $(echo s/a/b/) C:\dir\f.txt"#),
            r#"sed $(echo s/a/b/) C:/dir/f.txt"#
        );
        assert_eq!(
            preprocess_command(r#"awk $(echo 1) C:\dir\f.txt"#),
            r#"awk $(echo 1) C:/dir/f.txt"#
        );
        assert_eq!(
            preprocess_command(r#"rg $(cat p) /c/logs/a.log"#),
            r#"rg $(cat p) C:/logs/a.log"#
        );
    }

    #[test]
    fn unquoted_substitution_resumes_the_outer_word_and_path_policy() {
        for word in [
            r#"$(printf pre)"s:\d+""#,
            r#"$(printf p)$(printf re)"s:\d+""#,
            r#"pre$(printf f)'ix'"s:\d+""#,
            r#"-e$(printf pre)"s:\d+""#,
            r#"--regexp=$(printf pre)"s:\d+""#,
        ] {
            assert_eq!(
                preprocess_command(&format!(r#"rg {word} C:\dir\f.txt"#)),
                format!("rg {word} C:/dir/f.txt")
            );
        }
        assert_eq!(
            preprocess_command(r#"rg -g$(printf my).rs "s:\d+" C:\logs\a.rs"#),
            r#"rg -g$(printf my).rs "s:\d+" C:/logs/a.rs"#
        );
        assert_eq!(
            preprocess_command(r#"rg $(cat $(printf C:\p.txt))"s:\d+" > C:\out.txt"#),
            r#"rg $(cat $(printf C:/p.txt))"s:\d+" > C:/out.txt"#
        );
    }

    #[tokio::test]
    async fn regex_and_script_patterns_execute_without_windows_path_corruption() {
        let cases: &[(&str, i32, &str)] = &[
            (r#"echo pres:123 | rg $(printf pre)"s:\d+""#, 0, "pres:123"),
            (r#"echo preS:/ddd | rg $(printf pre)"s:\d+""#, 1, ""),
            (r#"echo "s:123" | rg -g$(printf my).rs "s:\d+""#, 0, "s:123"),
            (r#"echo "s:123" | rg "s:\d+""#, 0, "s:123"),
            (r#"echo "S:/ddd" | rg "s:\d+""#, 1, ""),
            (r#"echo "s:123" | grep -E "s:\d+""#, 0, "s:123"),
            (r#"echo "s:123" | rg -E utf-8 "s:\d+""#, 0, "s:123"),
            (r#"echo "s:123" | rg -ne"s:\d+""#, 0, "1:s:123"),
            (r#"echo "key=s:123" | sed -E "s/key=s:\d+/hit/""#, 0, "hit"),
            (r#"echo "key=s:123" | awk "/key=s:\d+/ {print}""#, 0, "key=s:123"),
        ];
        for (cmd, want_code, want_out) in cases {
            let res = run_command(cmd, None, Some(5_000))
                .await
                .unwrap_or_else(|e| panic!("cmd failed `{cmd}`: {e}"));
            assert_eq!(
                res.exit_code, *want_code,
                "exit code mismatch for `{cmd}`: stdout={:?} stderr={:?}",
                res.stdout, res.stderr
            );
            assert_eq!(
                res.stdout.trim(),
                *want_out,
                "stdout mismatch for `{cmd}`: stderr={:?}",
                res.stderr
            );
        }
    }

    #[tokio::test]
    async fn v150_security_heredoc_dev_null_gnu_and_jq_regressions() {
        let base = std::env::temp_dir().join(format!("fastsh_v150_integ_{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        let root = base.join("root");
        let outside = base.join("outside");
        fs::create_dir_all(&root).unwrap();
        fs::create_dir_all(&outside).unwrap();
        fs::write(outside.join("secret.txt"), "TOP_SECRET_150\n").unwrap();
        fs::write(root.join("sample.txt"), "alpha\nbeta\n").unwrap();
        fs::write(root.join("data.json"), "{\"id\":7,\"name\":\"fastsh\"}\n").unwrap();
        let root_s = root.to_string_lossy().to_string();
        let out_fwd = outside.to_string_lossy().replace('\\', "/");

        // 1. #99 #1: --root blocks command substitution inside ${...}
        let r = run_command_with_root(
            &format!("echo ${{UNSET:-$(cat < \"{out_fwd}/secret.txt\")}}"),
            Some(&root_s),
            Some(5_000),
            Some(&root),
        )
        .await
        .unwrap();
        assert_ne!(r.exit_code, 0, "stdout={:?} stderr={:?}", r.stdout, r.stderr);
        assert!(!r.stdout.contains("TOP_SECRET_150"), "leaked: {}", r.stdout);

        // 2. #99 #2 + tightened static_prefix: unquoted $VAR globbing blocked for outside, /*, C:/*
        for pat in [format!("{out_fwd}/*"), "/*".to_string(), "C:/*".to_string()] {
            let cmd = format!("P='{pat}'; echo $P");
            let r = run_command_with_root(&cmd, Some(&root_s), Some(5_000), Some(&root))
                .await
                .unwrap();
            assert_ne!(r.exit_code, 0, "pat={pat} stdout={:?} stderr={:?}", r.stdout, r.stderr);
            assert!(!r.stdout.contains("secret.txt"), "pat={pat} leaked: {}", r.stdout);
        }

        // 3. #99 #4: output redirects reject ADS, DOS device CON, and trailing dot
        for bad in ["echo x > file.txt:ads", "echo x > CON", "echo x > \"trailing.\""] {
            let r = run_command(bad, Some(&root_s), Some(5_000)).await.unwrap();
            assert_ne!(r.exit_code, 0, "bad redirect `{bad}` unexpectedly succeeded");
        }

        // 4. #99 #23 & #25: arithmetic short-circuit & 3-arg test precedence
        let r_arith = run_command(
            "echo $(( 0 ? 1/0 : 42 )) $(( 0 && 1/0 )) $(( 1 || 1/0 ))",
            Some(&root_s),
            Some(5_000),
        )
        .await
        .unwrap();
        assert_eq!(r_arith.exit_code, 0, "stderr={}", r_arith.stderr);
        assert_eq!(r_arith.stdout.trim(), "42 0 1");

        let r_test = run_command("test \"!\" = \"!\" && echo YES", Some(&root_s), Some(5_000))
            .await
            .unwrap();
        assert_eq!(r_test.exit_code, 0, "stderr={}", r_test.stderr);
        assert_eq!(r_test.stdout.trim(), "YES");

        // 5. #172: quoted heredocs preserve body verbatim without false ${...} expansion; << in arith/quotes & <<< work
        let ok_hd = run_command("cat <<'EOF'\n${foo.bar}\nEOF", Some(&root_s), Some(5_000))
            .await
            .unwrap();
        assert_eq!(ok_hd.exit_code, 0, "stderr={}", ok_hd.stderr);
        assert_eq!(ok_hd.stdout, "${foo.bar}\n");
        let r_sh = run_command("echo $((1 << 2)) '<<'", Some(&root_s), Some(5_000))
            .await
            .unwrap();
        assert_eq!(r_sh.exit_code, 0, "stderr={}", r_sh.stderr);
        assert_eq!(r_sh.stdout.trim(), "4 <<");

        // 6. #136: /dev/null works under --root as redirect and across all 8+ file builtins
        let r_redir = run_command_with_root(
            "echo hi > /dev/null && cat < /dev/null",
            Some(&root_s),
            Some(5_000),
            Some(&root),
        )
        .await
        .unwrap();
        assert_eq!(r_redir.exit_code, 0, "stderr={}", r_redir.stderr);
        for cmd in [
            "sort /dev/null",
            "sed 's/a/b/' /dev/null",
            "cut -c1 /dev/null",
            "awk '{print}' /dev/null",
            "jq . /dev/null",
            "diff /dev/null sample.txt",
        ] {
            let r = run_command_with_root(cmd, Some(&root_s), Some(5_000), Some(&root))
                .await
                .unwrap();
            let ok = if cmd.starts_with("diff ") {
                r.exit_code == 1 && r.stdout.contains("--- /dev/null")
            } else {
                r.exit_code == 0
            };
            assert!(ok, "cmd=`{cmd}` code={} out={:?} err={:?}", r.exit_code, r.stdout, r.stderr);
        }
        // #134 + #136: grep -c emits zero counts including /dev/null
        let r_gc = run_command_with_root(
            "grep -c nomatch sample.txt /dev/null",
            Some(&root_s),
            Some(5_000),
            Some(&root),
        )
        .await
        .unwrap();
        assert_eq!(r_gc.exit_code, 1, "stderr={}", r_gc.stderr);
        assert!(r_gc.stderr.is_empty(), "stderr={}", r_gc.stderr);
        assert!(r_gc.stdout.contains("sample.txt:0"), "stdout={}", r_gc.stdout);
        assert!(r_gc.stdout.contains("/dev/null:0"), "stdout={}", r_gc.stdout);

        // 7. #135 + #104: jq interpolation + --arg works; unsupported filter emits clear label (exit 3)
        let r_jq_ok = run_command(
            r#"jq -r --arg tag v1 '"\($tag):\(.id):\(.name)"' data.json"#,
            Some(&root_s),
            Some(5_000),
        )
        .await
        .unwrap();
        assert_eq!(r_jq_ok.exit_code, 0, "stderr={}", r_jq_ok.stderr);
        assert_eq!(r_jq_ok.stdout.trim(), "v1:7:fastsh");

        // Direct unpiped unsupported jq filter with mock external jq.cmd on PATH falls back cleanly
        let mock_bin = base.join("mock_jq_bin");
        fs::create_dir_all(&mock_bin).unwrap();
        fs::write(mock_bin.join("jq.cmd"), "@echo MOCK_JQ_FALLBACK\r\n").unwrap();
        let mut env_with_mock = std::collections::HashMap::new();
        env_with_mock.insert(
            std::ffi::OsString::from("PATH"),
            mock_bin.as_os_str().to_os_string(),
        );
        let r_jq_fb = exec::run_command_with_root_env_and_files_cancel_opts(
            "jq 'reduce .[] as $x (0; . + $x)' data.json",
            Some(&root_s),
            Some(5_000),
            None,
            Some(&env_with_mock),
            Vec::new(),
            None,
            false,
        )
        .await
        .unwrap();
        assert_eq!(r_jq_fb.exit_code, 0, "out={:?} err={:?}", r_jq_fb.stdout, r_jq_fb.stderr);
        assert!(r_jq_fb.stdout.contains("MOCK_JQ_FALLBACK"), "out={:?}", r_jq_fb.stdout);

        // 8. #82 sibling: uniq same-file in-place refuses lossy non-UTF-8 without corrupting disk
        let latin_path = root.join("latin.txt");
        let raw_latin = b"caf\xe9\ncaf\xe9\n";
        fs::write(&latin_path, raw_latin).unwrap();
        let mut unset_env = std::collections::HashMap::new();
        unset_env.insert(
            std::ffi::OsString::from("FASTSH_FALLBACK_ENCODING"),
            std::ffi::OsString::from(""),
        );
        let r_uniq = exec::run_command_with_root_env_and_files_cancel_opts(
            "uniq latin.txt latin.txt",
            Some(&root_s),
            Some(5_000),
            Some(&root),
            Some(&unset_env),
            Vec::new(),
            None,
            false,
        )
        .await
        .unwrap();
        assert_ne!(r_uniq.exit_code, 0, "uniq should refuse lossy in-place write");
        assert_eq!(fs::read(&latin_path).unwrap(), raw_latin);

        let _ = fs::remove_dir_all(&base);
    }
}
