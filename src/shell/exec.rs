use std::collections::HashMap;
use std::ffi::{OsStr, OsString};
use std::fs::File;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use deno_task_shell::parser::{
    self, IoFile, RedirectFd, RedirectOp, RedirectOpInput, RedirectOpOutput, SequentialList,
    WordPart,
};
use deno_task_shell::{
    execute_with_pipes, pipe, EnvChange, ExecuteResult, KillSignal, ShellCommand,
    ShellCommandContext, ShellOptions, ShellPipeReader, ShellPipeWriter, ShellState, SignalKind,
};
use futures::future::LocalBoxFuture;
use futures::FutureExt;

use crate::args::{FlagSpec, ParseOptions, PosixArgParser};
use crate::builtins_code::{
    run_jq_sync, run_outline_sync, run_slice_sync, JqCommand, OutlineCommand, SliceCommand,
};
use crate::builtins_text::{
    run_awk_sync, run_compact_sync, run_cut_sync, run_date_sync, run_du_sync, run_env_sync,
    run_fold_sync, run_hostname_sync, run_nl_sync, run_path_util_sync, run_printenv_sync,
    run_printf_sync, run_stat_sync, run_tee_sync, run_time_sync, run_touch_sync, run_tr_sync,
    run_which_sync, run_whoami_sync, run_xargs_sync, AwkCommand, CompactCommand, CutCommand,
    DuCommand, EnvCommand, FoldCommand, NlCommand, PathUtilCommand, PathUtilKind, PrintenvCommand,
    PrintfCommand, StatCommand, SysUtilCommand, SysUtilKind, TeeCommand, TimeCommand,
    TouchCommand, TrCommand, WhichCommand, XargsCommand,
};
use crate::encoding::{run_iconv_sync, IconvCommand};
use crate::hash_ops::{run_hash_sync, HashAlgo, HashCommand};
use crate::runner_win;
use crate::web;
use crate::workspace_cache;

use super::fence::{
    blocked_root_err, canonicalize_clean, check_path_within_clean_root, is_null_device,
    is_reparse_or_symlink, resolve_arg_path, resolve_cwd, resolve_safe_write_target,
    DirTargetPolicy, ExecCtx, NullDevicePolicy, PathAccess, ResolvedWriteTarget,
};
use super::fs_ops::{
    arg_strings, run_cat_sync, run_cp_sync, run_head_or_tail_sync, run_ls_sync, run_mkdir_sync,
    run_mv_sync, run_rm_sync, run_wc_sync, stdin_is_connected, CatCommand, GuardedCdCommand,
    GuardedCpCommand, GuardedMkdirCommand, GuardedMvCommand, GuardedRmCommand, HeadCommand,
    LsCommand, PipeReadAdapter, TailCommand, WcCommand,
};
use super::preprocess::{
    collect_ast_commands, decode_param_payload, eval_arith_expr, extract_heredocs,
    find_arith_close, find_cmd_subst_close, find_param_close, is_arith_subst_list,
    is_param_subst_list, literal_simple_command, literal_word_text, param_glob_strip,
    parse_param_spec, preprocess_arithmetic, preprocess_command_cow, preprocess_multiple_redirects,
    preprocess_param_expansions, rewrite_dynamic_commands, rewrite_shell_words_into,
    split_heredoc_body, unescape_backtick_body, uppercase_var_names, validate_shell_complexity,
    AstWalkInfo, FetchPipeSpec, HeredocPiece, MultiRedirOp, MultiRedirSpec, ParamOp, RewriteEntry,
    RewriteTable, ARITH_EXEC_INTERNAL, DYN_EXEC_INTERNAL, MAX_SHELL_NEST_DEPTH,
    MULTI_REDIR_INTERNAL, PARAM_EXEC_INTERNAL, WORD_EXEC_INTERNAL, WORD_SETVAR_INTERNAL,
};
use super::search::{
    run_fd_full_sync, run_find_raw_sync, run_search_sync, FdCommand, FindCommand, SearchCommand,
};
use super::text_ops::{
    run_diff_sync, run_sed_sync, run_sort_sync, run_uniq_sync, DiffCommand, SedCommand,
    SortCommand, UniqCommand,
};
use super::{CancelHandle, ExecStats, RunOutput};

// ============================================================================
// Declarative `BuiltinRegistry`
// ============================================================================

#[derive(Clone, Copy, PartialEq, Eq)]
enum DirectTier {
    None,
    Fast,
    Instant,
}

type DenoFactory =
    fn(&ExecCtx, &AstWalkInfo, Option<Instant>) -> Option<Rc<dyn ShellCommand>>;
type DirectDispatchFn = fn(
    &str,
    &[String],
    &Path,
    &HashMap<OsString, OsString>,
    &ExecCtx,
    Option<ShellPipeReader>,
) -> (i32, String, String);

struct BuiltinSpec {
    name: &'static str,
    deno_factory: Option<DenoFactory>,
    direct_dispatch: Option<DirectDispatchFn>,
    direct_tier: DirectTier,
    case_sensitive_deno: bool,
    control_flow: bool,
    needs_process_env: bool,
}

impl BuiltinSpec {
    const fn deno_only(
        name: &'static str,
        deno_factory: Option<DenoFactory>,
        case_sensitive_deno: bool,
        control_flow: bool,
    ) -> Self {
        Self {
            name,
            deno_factory,
            direct_dispatch: None,
            direct_tier: DirectTier::None,
            case_sensitive_deno,
            control_flow,
            needs_process_env: false,
        }
    }

    const fn full(
        name: &'static str,
        deno_factory: Option<DenoFactory>,
        direct_dispatch: DirectDispatchFn,
        direct_tier: DirectTier,
        case_sensitive_deno: bool,
        control_flow: bool,
    ) -> Self {
        Self {
            name,
            deno_factory,
            direct_dispatch: Some(direct_dispatch),
            direct_tier,
            case_sensitive_deno,
            control_flow,
            needs_process_env: false,
        }
    }

    const fn with_env(mut self) -> Self {
        self.needs_process_env = true;
        self
    }
}

pub(super) fn format_echo_output_bytes(args: &[String]) -> Vec<u8> {
    let mut no_newline = false;
    let mut interpret_escapes = false;
    let mut idx = 0;
    while idx < args.len() {
        let a = &args[idx];
        if a.starts_with('-')
            && a.len() > 1
            && a[1..].chars().all(|c| matches!(c, 'n' | 'e' | 'E'))
        {
            for c in a[1..].chars() {
                match c {
                    'n' => no_newline = true,
                    'e' => interpret_escapes = true,
                    'E' => interpret_escapes = false,
                    _ => {}
                }
            }
            idx += 1;
        } else {
            break;
        }
    }
    let joined = args[idx..].join(" ");
    let mut out = if interpret_escapes {
        let bytes = joined.as_bytes();
        let mut buf = Vec::with_capacity(bytes.len() + 1);
        let mut i = 0;
        while i < bytes.len() {
            if bytes[i] == b'\\' {
                i += 1;
                if i >= bytes.len() {
                    buf.push(b'\\');
                    break;
                }
                match bytes[i] {
                    b'n' => {
                        buf.push(b'\n');
                        i += 1;
                    }
                    b'r' => {
                        buf.push(b'\r');
                        i += 1;
                    }
                    b't' => {
                        buf.push(b'\t');
                        i += 1;
                    }
                    b'\\' => {
                        buf.push(b'\\');
                        i += 1;
                    }
                    b'a' => {
                        buf.push(0x07);
                        i += 1;
                    }
                    b'b' => {
                        buf.push(0x08);
                        i += 1;
                    }
                    b'f' => {
                        buf.push(0x0c);
                        i += 1;
                    }
                    b'v' => {
                        buf.push(0x0b);
                        i += 1;
                    }
                    b'e' | b'E' => {
                        buf.push(0x1b);
                        i += 1;
                    }
                    b'c' => return buf,
                    b'0' => {
                        i += 1;
                        let mut val: u32 = 0;
                        let mut count = 0;
                        while count < 3 && i < bytes.len() && matches!(bytes[i], b'0'..=b'7') {
                            val = (val * 8 + (bytes[i] - b'0') as u32) & 0xff;
                            i += 1;
                            count += 1;
                        }
                        buf.push(val as u8);
                    }
                    b'x' => {
                        i += 1;
                        let mut val: u8 = 0;
                        let mut count = 0;
                        while count < 2 && i < bytes.len() {
                            let d = match bytes[i] {
                                b'0'..=b'9' => Some(bytes[i] - b'0'),
                                b'a'..=b'f' => Some(bytes[i] - b'a' + 10),
                                b'A'..=b'F' => Some(bytes[i] - b'A' + 10),
                                _ => None,
                            };
                            if let Some(digit) = d {
                                val = val * 16 + digit;
                                i += 1;
                                count += 1;
                            } else {
                                break;
                            }
                        }
                        if count == 0 {
                            buf.extend_from_slice(b"\\x");
                        } else {
                            buf.push(val);
                        }
                    }
                    other => {
                        buf.push(b'\\');
                        buf.push(other);
                        i += 1;
                    }
                }
            } else {
                buf.push(bytes[i]);
                i += 1;
            }
        }
        buf
    } else {
        joined.into_bytes()
    };
    if !no_newline {
        out.push(b'\n');
    }
    out
}

fn format_echo_output(args: &[String], ctx: &ExecCtx) -> String {
    let decoded = crate::encoding::decode_vec_smart(
        format_echo_output_bytes(args),
        ctx.fallback_preference(),
        true,
    );
    ctx.record_lossy_replacements(decoded.invalid_sequences);
    decoded.text
}

fn d_echo(
    _n: &str,
    args: &[String],
    _cwd: &Path,
    _env: &HashMap<OsString, OsString>,
    ctx: &ExecCtx,
    _stdin: Option<ShellPipeReader>,
) -> (i32, String, String) {
    (0, format_echo_output(args, ctx), String::new())
}

fn d_true(
    _n: &str,
    _args: &[String],
    _cwd: &Path,
    _env: &HashMap<OsString, OsString>,
    _ctx: &ExecCtx,
    _stdin: Option<ShellPipeReader>,
) -> (i32, String, String) {
    (0, String::new(), String::new())
}

fn d_false(
    _n: &str,
    _args: &[String],
    _cwd: &Path,
    _env: &HashMap<OsString, OsString>,
    _ctx: &ExecCtx,
    _stdin: Option<ShellPipeReader>,
) -> (i32, String, String) {
    (1, String::new(), String::new())
}

fn d_pwd(
    _n: &str,
    _args: &[String],
    cwd: &Path,
    _env: &HashMap<OsString, OsString>,
    _ctx: &ExecCtx,
    _stdin: Option<ShellPipeReader>,
) -> (i32, String, String) {
    (0, format!("{}\n", cwd.display()), String::new())
}

fn d_test(
    name: &str,
    args: &[String],
    cwd: &Path,
    _env: &HashMap<OsString, OsString>,
    ctx: &ExecCtx,
    _stdin: Option<ShellPipeReader>,
) -> (i32, String, String) {
    run_test_sync(args, cwd, ctx, name == "[")
}

fn d_wc(
    _n: &str,
    args: &[String],
    cwd: &Path,
    _env: &HashMap<OsString, OsString>,
    ctx: &ExecCtx,
    stdin: Option<ShellPipeReader>,
) -> (i32, String, String) {
    run_with_captured_pipes(ctx, stdin, |st, out, err| run_wc_sync(args, cwd, ctx, st, out, err))
}

fn d_search(
    name: &str,
    args: &[String],
    cwd: &Path,
    env: &HashMap<OsString, OsString>,
    ctx: &ExecCtx,
    mut stdin: Option<ShellPipeReader>,
) -> (i32, String, String) {
    let is_rg = name == "rg";
    let has_stdin = stdin.as_ref().is_some_and(stdin_is_connected);
    match run_search_sync(
        is_rg,
        args,
        cwd,
        has_stdin,
        stdin.as_mut(),
        Some(env),
        ctx,
    ) {
        Ok((code, o, e)) => (code, o, e),
        Err((code, e)) => (code, String::new(), format!("{e}\n")),
    }
}

fn d_fd(
    _n: &str,
    args: &[String],
    cwd: &Path,
    _env: &HashMap<OsString, OsString>,
    ctx: &ExecCtx,
    _stdin: Option<ShellPipeReader>,
) -> (i32, String, String) {
    match run_fd_full_sync(args, cwd, ctx) {
        Ok((code, out, err)) => (code, out, err),
        Err(e) => (
            if e.starts_with("[blocked by --root") { 1 } else { 2 },
            String::new(),
            format!("fd: {e}\n"),
        ),
    }
}

fn d_find(
    _n: &str,
    args: &[String],
    cwd: &Path,
    env: &HashMap<OsString, OsString>,
    ctx: &ExecCtx,
    _stdin: Option<ShellPipeReader>,
) -> (i32, String, String) {
    match run_find_raw_sync(args, cwd, env, ctx) {
        Ok(found) => {
            let pref = ctx.fallback_preference();
            let (dec_out, raw_bin) = crate::encoding::decode_vec_smart_preserving_binary(
                found.stdout,
                pref,
                true,
                ctx.stats.ephemeral,
            );
            ctx.stats.meta.lock().raw_stdout_bytes = raw_bin;
            let dec_err = crate::encoding::decode_vec_smart(found.stderr, pref, true);
            ctx.record_lossy_replacements(dec_out.invalid_sequences + dec_err.invalid_sequences);
            (found.code, dec_out.text, dec_err.text)
        }
        Err(e) => (
            if e.starts_with("[blocked by --root") { 1 } else { 2 },
            String::new(),
            format!("find: {e}\n"),
        ),
    }
}

fn d_ls(
    _n: &str,
    args: &[String],
    cwd: &Path,
    _env: &HashMap<OsString, OsString>,
    ctx: &ExecCtx,
    _stdin: Option<ShellPipeReader>,
) -> (i32, String, String) {
    match run_ls_sync(args, cwd, ctx) {
        Ok((code, out, err)) => (code, out, err),
        Err(e) => (
            if e.starts_with("[blocked by --root") { 1 } else { 2 },
            String::new(),
            format!("ls: {e}\n"),
        ),
    }
}

fn d_cat(
    _n: &str,
    args: &[String],
    cwd: &Path,
    _env: &HashMap<OsString, OsString>,
    ctx: &ExecCtx,
    stdin: Option<ShellPipeReader>,
) -> (i32, String, String) {
    run_with_captured_pipes(ctx, stdin, |st, out, err| run_cat_sync(args, cwd, ctx, st, out, err))
}

fn d_head_tail(
    name: &str,
    args: &[String],
    cwd: &Path,
    _env: &HashMap<OsString, OsString>,
    ctx: &ExecCtx,
    stdin: Option<ShellPipeReader>,
) -> (i32, String, String) {
    let is_head = name == "head";
    run_with_captured_pipes(ctx, stdin, |st, out, err| {
        run_head_or_tail_sync(is_head, args, cwd, ctx, st, out, err)
    })
}

fn d_sort(
    _n: &str,
    args: &[String],
    cwd: &Path,
    _env: &HashMap<OsString, OsString>,
    ctx: &ExecCtx,
    stdin: Option<ShellPipeReader>,
) -> (i32, String, String) {
    run_with_captured_pipes(ctx, stdin, |st, out, err| run_sort_sync(args, cwd, ctx, st, out, err))
}

fn d_uniq(
    _n: &str,
    args: &[String],
    cwd: &Path,
    _env: &HashMap<OsString, OsString>,
    ctx: &ExecCtx,
    stdin: Option<ShellPipeReader>,
) -> (i32, String, String) {
    run_with_captured_pipes(ctx, stdin, |st, out, err| run_uniq_sync(args, cwd, ctx, st, out, err))
}

fn d_sed(
    _n: &str,
    args: &[String],
    cwd: &Path,
    _env: &HashMap<OsString, OsString>,
    ctx: &ExecCtx,
    stdin: Option<ShellPipeReader>,
) -> (i32, String, String) {
    run_with_captured_pipes(ctx, stdin, |st, out, err| run_sed_sync(args, cwd, ctx, st, out, err))
}

fn d_diff(
    _n: &str,
    args: &[String],
    cwd: &Path,
    _env: &HashMap<OsString, OsString>,
    ctx: &ExecCtx,
    stdin: Option<ShellPipeReader>,
) -> (i32, String, String) {
    run_with_captured_pipes(ctx, stdin, |st, out, err| run_diff_sync(args, cwd, ctx, st, out, err))
}

fn d_mkdir(
    _n: &str,
    args: &[String],
    cwd: &Path,
    _env: &HashMap<OsString, OsString>,
    ctx: &ExecCtx,
    _stdin: Option<ShellPipeReader>,
) -> (i32, String, String) {
    run_mkdir_sync(args, cwd, ctx)
}

fn d_rm(
    _n: &str,
    args: &[String],
    cwd: &Path,
    _env: &HashMap<OsString, OsString>,
    ctx: &ExecCtx,
    _stdin: Option<ShellPipeReader>,
) -> (i32, String, String) {
    run_rm_sync(args, cwd, ctx)
}

fn d_cp(
    _n: &str,
    args: &[String],
    cwd: &Path,
    _env: &HashMap<OsString, OsString>,
    ctx: &ExecCtx,
    _stdin: Option<ShellPipeReader>,
) -> (i32, String, String) {
    run_cp_sync(args, cwd, ctx)
}

fn d_mv(
    _n: &str,
    args: &[String],
    cwd: &Path,
    _env: &HashMap<OsString, OsString>,
    ctx: &ExecCtx,
    _stdin: Option<ShellPipeReader>,
) -> (i32, String, String) {
    run_mv_sync(args, cwd, ctx)
}

fn d_outline(
    _n: &str,
    args: &[String],
    cwd: &Path,
    _env: &HashMap<OsString, OsString>,
    ctx: &ExecCtx,
    _stdin: Option<ShellPipeReader>,
) -> (i32, String, String) {
    run_outline_sync(args, cwd, ctx)
}

fn d_slice(
    _n: &str,
    args: &[String],
    cwd: &Path,
    _env: &HashMap<OsString, OsString>,
    ctx: &ExecCtx,
    _stdin: Option<ShellPipeReader>,
) -> (i32, String, String) {
    run_slice_sync(args, cwd, ctx)
}

fn d_jq(
    _n: &str,
    args: &[String],
    cwd: &Path,
    _env: &HashMap<OsString, OsString>,
    ctx: &ExecCtx,
    stdin: Option<ShellPipeReader>,
) -> (i32, String, String) {
    run_with_captured_pipes(ctx, stdin, |st, out, err| run_jq_sync(args, cwd, ctx, st, out, err))
}

fn d_iconv(
    _n: &str,
    args: &[String],
    cwd: &Path,
    _env: &HashMap<OsString, OsString>,
    ctx: &ExecCtx,
    stdin: Option<ShellPipeReader>,
) -> (i32, String, String) {
    run_with_captured_pipes(ctx, stdin, |st, out, err| run_iconv_sync(args, cwd, ctx, st, out, err))
}

fn d_cut(
    _n: &str,
    args: &[String],
    cwd: &Path,
    _env: &HashMap<OsString, OsString>,
    ctx: &ExecCtx,
    stdin: Option<ShellPipeReader>,
) -> (i32, String, String) {
    run_with_captured_pipes(ctx, stdin, |st, out, err| run_cut_sync(args, cwd, ctx, st, out, err))
}

fn d_tr(
    _n: &str,
    args: &[String],
    _cwd: &Path,
    _env: &HashMap<OsString, OsString>,
    ctx: &ExecCtx,
    stdin: Option<ShellPipeReader>,
) -> (i32, String, String) {
    run_with_captured_pipes(ctx, stdin, |st, out, err| run_tr_sync(args, st, out, err))
}

fn d_tee(
    _n: &str,
    args: &[String],
    cwd: &Path,
    _env: &HashMap<OsString, OsString>,
    ctx: &ExecCtx,
    stdin: Option<ShellPipeReader>,
) -> (i32, String, String) {
    run_with_captured_pipes(ctx, stdin, |st, out, err| run_tee_sync(args, cwd, ctx, st, out, err))
}

fn d_xargs(
    _n: &str,
    args: &[String],
    cwd: &Path,
    env: &HashMap<OsString, OsString>,
    ctx: &ExecCtx,
    stdin: Option<ShellPipeReader>,
) -> (i32, String, String) {
    run_with_captured_pipes(ctx, stdin, |st, out, err| {
        run_xargs_sync(args, cwd, env, ctx, st, out, err)
    })
}

fn d_nl(
    _n: &str,
    args: &[String],
    cwd: &Path,
    _env: &HashMap<OsString, OsString>,
    ctx: &ExecCtx,
    stdin: Option<ShellPipeReader>,
) -> (i32, String, String) {
    run_with_captured_pipes(ctx, stdin, |st, out, err| run_nl_sync(args, cwd, ctx, st, out, err))
}

fn d_stat(
    _n: &str,
    args: &[String],
    cwd: &Path,
    _env: &HashMap<OsString, OsString>,
    ctx: &ExecCtx,
    _stdin: Option<ShellPipeReader>,
) -> (i32, String, String) {
    run_stat_sync(args, cwd, ctx)
}

fn d_du(
    _n: &str,
    args: &[String],
    cwd: &Path,
    _env: &HashMap<OsString, OsString>,
    ctx: &ExecCtx,
    _stdin: Option<ShellPipeReader>,
) -> (i32, String, String) {
    run_du_sync(args, cwd, ctx)
}

fn d_path_util(
    name: &str,
    args: &[String],
    cwd: &Path,
    _env: &HashMap<OsString, OsString>,
    ctx: &ExecCtx,
    _stdin: Option<ShellPipeReader>,
) -> (i32, String, String) {
    let kind = match name {
        "basename" => PathUtilKind::Basename,
        "dirname" => PathUtilKind::Dirname,
        _ => PathUtilKind::Realpath,
    };
    run_path_util_sync(kind, args, cwd, ctx)
}

fn d_touch(
    _n: &str,
    args: &[String],
    cwd: &Path,
    _env: &HashMap<OsString, OsString>,
    ctx: &ExecCtx,
    _stdin: Option<ShellPipeReader>,
) -> (i32, String, String) {
    run_touch_sync(args, cwd, ctx)
}

fn d_printf(
    _n: &str,
    args: &[String],
    _cwd: &Path,
    _env: &HashMap<OsString, OsString>,
    _ctx: &ExecCtx,
    _stdin: Option<ShellPipeReader>,
) -> (i32, String, String) {
    run_printf_sync(args)
}

fn parse_sleep_duration(raw: &str) -> Result<Duration, String> {
    if raw.is_empty() {
        return Err("sleep: invalid time interval ''".to_string());
    }
    let (num_str, mult) = match raw.as_bytes().last().copied() {
        Some(b's') => (&raw[..raw.len() - 1], 1.0_f64),
        Some(b'm') => (&raw[..raw.len() - 1], 60.0_f64),
        Some(b'h') => (&raw[..raw.len() - 1], 3600.0_f64),
        Some(b'd') => (&raw[..raw.len() - 1], 86400.0_f64),
        _ => (raw, 1.0_f64),
    };
    let val: f64 = num_str
        .parse()
        .map_err(|_| format!("sleep: invalid time interval '{raw}'"))?;
    if !val.is_finite() || val < 0.0 {
        return Err(format!("sleep: invalid time interval '{raw}'"));
    }
    let secs = val * mult;
    if !secs.is_finite() {
        return Err(format!("sleep: invalid time interval '{raw}'"));
    }
    Ok(Duration::from_secs_f64(secs.min(86_400.0 * 365.0)))
}

fn d_sleep(
    _n: &str,
    args: &[String],
    _cwd: &Path,
    _env: &HashMap<OsString, OsString>,
    ctx: &ExecCtx,
    _stdin: Option<ShellPipeReader>,
) -> (i32, String, String) {
    if args.is_empty() {
        return (1, String::new(), "sleep: missing operand\n".to_string());
    }
    let mut total = Duration::ZERO;
    for a in args {
        match parse_sleep_duration(a) {
            Ok(d) => total = total.saturating_add(d),
            Err(e) => return (1, String::new(), format!("{e}\n")),
        }
    }
    let start = Instant::now();
    while start.elapsed() < total {
        if ctx.stats.abort_flag.load(Ordering::Relaxed) {
            return (124, String::new(), String::new());
        }
        let rem = total.saturating_sub(start.elapsed());
        std::thread::sleep(rem.min(Duration::from_millis(25)));
    }
    (0, String::new(), String::new())
}

fn d_hash(
    name: &str,
    args: &[String],
    cwd: &Path,
    _env: &HashMap<OsString, OsString>,
    ctx: &ExecCtx,
    stdin: Option<ShellPipeReader>,
) -> (i32, String, String) {
    let Some(algo) = HashAlgo::from_cmd_name(name) else {
        return (127, String::new(), format!("{name}: command not found\n"));
    };
    run_hash_sync(algo, args, cwd, ctx, stdin)
}

fn d_which(
    _n: &str,
    args: &[String],
    cwd: &Path,
    env: &HashMap<OsString, OsString>,
    _ctx: &ExecCtx,
    _stdin: Option<ShellPipeReader>,
) -> (i32, String, String) {
    run_which_sync(args, cwd, env)
}

fn d_fold(
    _n: &str,
    args: &[String],
    cwd: &Path,
    _env: &HashMap<OsString, OsString>,
    ctx: &ExecCtx,
    stdin: Option<ShellPipeReader>,
) -> (i32, String, String) {
    run_with_captured_pipes(ctx, stdin, |st, out, err| run_fold_sync(args, cwd, ctx, st, out, err))
}

fn d_compact(
    _n: &str,
    args: &[String],
    cwd: &Path,
    _env: &HashMap<OsString, OsString>,
    ctx: &ExecCtx,
    stdin: Option<ShellPipeReader>,
) -> (i32, String, String) {
    run_with_captured_pipes(ctx, stdin, |st, out, err| {
        run_compact_sync(args, cwd, ctx, st, out, err)
    })
}

fn d_awk(
    _n: &str,
    args: &[String],
    cwd: &Path,
    _env: &HashMap<OsString, OsString>,
    ctx: &ExecCtx,
    stdin: Option<ShellPipeReader>,
) -> (i32, String, String) {
    run_with_captured_pipes(ctx, stdin, |st, out, err| run_awk_sync(args, cwd, ctx, st, out, err))
}

fn d_env(
    _n: &str,
    args: &[String],
    cwd: &Path,
    env: &HashMap<OsString, OsString>,
    ctx: &ExecCtx,
    stdin: Option<ShellPipeReader>,
) -> (i32, String, String) {
    run_with_captured_pipes(ctx, stdin, |st, out, err| {
        let s_opt = if stdin_is_connected(&st) {
            Some(st)
        } else {
            None
        };
        run_env_sync(args, cwd, env, ctx, s_opt, out, err)
    })
}

fn d_sys_util(
    name: &str,
    args: &[String],
    _cwd: &Path,
    env: &HashMap<OsString, OsString>,
    _ctx: &ExecCtx,
    _stdin: Option<ShellPipeReader>,
) -> (i32, String, String) {
    match name {
        "date" => run_date_sync(args),
        "hostname" => run_hostname_sync(args, env),
        _ => run_whoami_sync(args, env),
    }
}

fn d_printenv(
    _n: &str,
    args: &[String],
    _cwd: &Path,
    env: &HashMap<OsString, OsString>,
    ctx: &ExecCtx,
    _stdin: Option<ShellPipeReader>,
) -> (i32, String, String) {
    run_with_captured_pipes(ctx, None, |_st, out, err| run_printenv_sync(args, env, out, err))
}

fn d_time(
    _n: &str,
    args: &[String],
    cwd: &Path,
    env: &HashMap<OsString, OsString>,
    ctx: &ExecCtx,
    stdin: Option<ShellPipeReader>,
) -> (i32, String, String) {
    run_with_captured_pipes(ctx, stdin, |st, out, err| {
        let s_opt = if stdin_is_connected(&st) {
            Some(st)
        } else {
            None
        };
        run_time_sync(args, cwd, env, ctx, s_opt, out, err)
    })
}

fn d_fetch(
    _n: &str,
    args: &[String],
    cwd: &Path,
    env: &HashMap<OsString, OsString>,
    ctx: &ExecCtx,
    _stdin: Option<ShellPipeReader>,
) -> (i32, String, String) {
    let opts = match parse_fetch_args(args, cwd, None, ctx) {
        Ok(Some(o)) => o,
        Ok(None) => return (0, FETCH_USAGE.to_string(), String::new()),
        Err(msg) => {
            let code = if msg.starts_with("[blocked by --root") { 1 } else { 2 };
            return (code, String::new(), format!("{msg}\n"));
        }
    };
    let out_saved = opts.out_file.clone();
    let res = block_on_tokio_future(web::fetch_url_with_root_env(
        opts,
        ctx.root.as_deref(),
        Some(env),
    ));
    if let Some(p) = out_saved {
        if res.exit_code == 0 {
            workspace_cache::global().invalidate_file_mutation(&p, true);
        }
    }
    ctx.stats.meta.lock().web_tag = Some(res.web_tag);
    ctx.stats.web_hits.fetch_add(1, Ordering::Relaxed);
    ctx.stats
        .web_raw_bytes
        .fetch_add(res.original_bytes, Ordering::Relaxed);
    if res.from_cache {
        ctx.stats.web_cached_hits.fetch_add(1, Ordering::Relaxed);
    }
    (res.exit_code, res.stdout, res.stderr)
}

fn d_websearch(
    _n: &str,
    args: &[String],
    _cwd: &Path,
    env: &HashMap<OsString, OsString>,
    ctx: &ExecCtx,
    _stdin: Option<ShellPipeReader>,
) -> (i32, String, String) {
    let opts = match parse_websearch_args(args) {
        Ok(Some(o)) => o,
        Ok(None) => return (0, WEBSEARCH_USAGE.to_string(), String::new()),
        Err(msg) => return (2, String::new(), format!("{msg}\n")),
    };
    let res = block_on_tokio_future(web::run_websearch_with_env(opts, env));
    ctx.stats.meta.lock().web_tag = Some(res.web_tag);
    ctx.stats
        .web_hits
        .fetch_add(res.fetched_pages.max(1), Ordering::Relaxed);
    ctx.stats
        .web_raw_bytes
        .fetch_add(res.original_bytes, Ordering::Relaxed);
    ctx.stats
        .web_cached_hits
        .fetch_add(res.cached_hits, Ordering::Relaxed);
    (res.exit_code, res.stdout, res.stderr)
}

static BUILTIN_REGISTRY: &[BuiltinSpec] = &[
    BuiltinSpec::full("rg", Some(|c, _, _| Some(Rc::new(SearchCommand { is_rg: true, ctx: c.clone() }))), d_search, DirectTier::Fast, false, false),
    BuiltinSpec::full("grep", Some(|c, _, _| Some(Rc::new(SearchCommand { is_rg: false, ctx: c.clone() }))), d_search, DirectTier::Fast, false, false),
    BuiltinSpec::full("fd", Some(|c, _, _| Some(Rc::new(FdCommand { ctx: c.clone() }))), d_fd, DirectTier::Fast, false, false),
    BuiltinSpec::full("find", Some(|c, _, _| Some(Rc::new(FindCommand { ctx: c.clone() }))), d_find, DirectTier::None, false, false),
    BuiltinSpec::full("ls", Some(|c, _, _| Some(Rc::new(LsCommand { ctx: c.clone() }))), d_ls, DirectTier::Fast, false, false),
    BuiltinSpec::full("cat", Some(|c, _, _| Some(Rc::new(CatCommand { ctx: c.clone() }))), d_cat, DirectTier::Fast, false, false),
    BuiltinSpec::full("head", Some(|c, _, _| Some(Rc::new(HeadCommand { ctx: c.clone() }))), d_head_tail, DirectTier::Fast, false, false),
    BuiltinSpec::full("tail", Some(|c, _, _| Some(Rc::new(TailCommand { ctx: c.clone() }))), d_head_tail, DirectTier::Fast, false, false),
    BuiltinSpec::full("wc", Some(|c, _, _| Some(Rc::new(WcCommand { ctx: c.clone() }))), d_wc, DirectTier::Fast, false, false),
    BuiltinSpec::full("sort", Some(|c, _, _| Some(Rc::new(SortCommand { ctx: c.clone() }))), d_sort, DirectTier::Fast, false, false),
    BuiltinSpec::full("uniq", Some(|c, _, _| Some(Rc::new(UniqCommand { ctx: c.clone() }))), d_uniq, DirectTier::Fast, false, false),
    BuiltinSpec::full("sed", Some(|c, _, _| Some(Rc::new(SedCommand { ctx: c.clone() }))), d_sed, DirectTier::Fast, false, false),
    BuiltinSpec::full("diff", Some(|c, _, _| Some(Rc::new(DiffCommand { ctx: c.clone() }))), d_diff, DirectTier::Fast, false, false),
    BuiltinSpec::full("[", Some(|c, _, _| Some(Rc::new(BracketTestCommand { ctx: c.clone() }))), d_test, DirectTier::None, false, true),
    BuiltinSpec::full("cut", Some(|c, _, _| Some(Rc::new(CutCommand { ctx: c.clone() }))), d_cut, DirectTier::Fast, false, false),
    BuiltinSpec::full("tr", Some(|c, _, _| Some(Rc::new(TrCommand { stats: c.stats.clone() }))), d_tr, DirectTier::Fast, false, false),
    BuiltinSpec::full("tee", Some(|c, _, _| Some(Rc::new(TeeCommand { ctx: c.clone() }))), d_tee, DirectTier::None, false, false),
    BuiltinSpec::full("xargs", Some(|c, _, _| Some(Rc::new(XargsCommand { ctx: c.clone() }))), d_xargs, DirectTier::None, false, false),
    BuiltinSpec::full("nl", Some(|c, _, _| Some(Rc::new(NlCommand { ctx: c.clone() }))), d_nl, DirectTier::Fast, false, false),
    BuiltinSpec::full("stat", Some(|c, _, _| Some(Rc::new(StatCommand { ctx: c.clone() }))), d_stat, DirectTier::Fast, false, false),
    BuiltinSpec::full("du", Some(|c, _, _| Some(Rc::new(DuCommand { ctx: c.clone() }))), d_du, DirectTier::Fast, false, false),
    BuiltinSpec::full("basename", Some(|c, _, _| Some(Rc::new(PathUtilCommand { ctx: c.clone(), kind: PathUtilKind::Basename }))), d_path_util, DirectTier::Instant, false, false),
    BuiltinSpec::full("dirname", Some(|c, _, _| Some(Rc::new(PathUtilCommand { ctx: c.clone(), kind: PathUtilKind::Dirname }))), d_path_util, DirectTier::Instant, false, false),
    BuiltinSpec::full("realpath", Some(|c, _, _| Some(Rc::new(PathUtilCommand { ctx: c.clone(), kind: PathUtilKind::Realpath }))), d_path_util, DirectTier::Fast, false, false),
    BuiltinSpec::full("touch", Some(|c, _, _| Some(Rc::new(TouchCommand { ctx: c.clone() }))), d_touch, DirectTier::None, false, false),
    BuiltinSpec::full("printf", Some(|c, _, _| Some(Rc::new(PrintfCommand { stats: c.stats.clone() }))), d_printf, DirectTier::Fast, false, false),
    BuiltinSpec::full("which", Some(|c, _, _| Some(Rc::new(WhichCommand { stats: c.stats.clone() }))), d_which, DirectTier::None, false, false),
    BuiltinSpec::full("env", Some(|c, _, _| Some(Rc::new(EnvCommand { ctx: c.clone() }))), d_env, DirectTier::None, false, false),
    BuiltinSpec::full("date", Some(|c, _, _| Some(Rc::new(SysUtilCommand { ctx: c.clone(), kind: SysUtilKind::Date }))), d_sys_util, DirectTier::Instant, false, false),
    BuiltinSpec::full("hostname", Some(|c, _, _| Some(Rc::new(SysUtilCommand { ctx: c.clone(), kind: SysUtilKind::Hostname }))), d_sys_util, DirectTier::Instant, false, false).with_env(),
    BuiltinSpec::full("whoami", Some(|c, _, _| Some(Rc::new(SysUtilCommand { ctx: c.clone(), kind: SysUtilKind::Whoami }))), d_sys_util, DirectTier::Instant, false, false).with_env(),
    BuiltinSpec::full("printenv", Some(|c, _, _| Some(Rc::new(PrintenvCommand { ctx: c.clone() }))), d_printenv, DirectTier::Instant, false, false).with_env(),
    BuiltinSpec::full("time", Some(|c, _, _| Some(Rc::new(TimeCommand { ctx: c.clone() }))), d_time, DirectTier::Fast, false, false).with_env(),
    BuiltinSpec::full("fold", Some(|c, _, _| Some(Rc::new(FoldCommand { ctx: c.clone() }))), d_fold, DirectTier::Fast, false, false),
    BuiltinSpec::full("compact", Some(|c, _, _| Some(Rc::new(CompactCommand { ctx: c.clone() }))), d_compact, DirectTier::Fast, false, false),
    BuiltinSpec::full("awk", Some(|c, _, _| Some(Rc::new(AwkCommand { ctx: c.clone() }))), d_awk, DirectTier::Fast, false, false),
    BuiltinSpec::full("jq", Some(|c, _, _| Some(Rc::new(JqCommand { ctx: c.clone() }))), d_jq, DirectTier::Fast, false, false),
    BuiltinSpec::full("iconv", Some(|c, _, _| Some(Rc::new(IconvCommand { ctx: c.clone() }))), d_iconv, DirectTier::Fast, false, false),
    BuiltinSpec::full("outline", Some(|c, _, _| Some(Rc::new(OutlineCommand { ctx: c.clone() }))), d_outline, DirectTier::Fast, false, false),
    BuiltinSpec::full("slice", Some(|c, _, _| Some(Rc::new(SliceCommand { ctx: c.clone() }))), d_slice, DirectTier::Fast, false, false),
    BuiltinSpec::full(
        "fetch",
        Some(|c, info, _| {
            Some(Rc::new(FetchCommand {
                ctx: c.clone(),
                fetch_pipes: Arc::new(info.fetch_pipes.clone()),
                has_unpiped_fetch: info.has_unpiped_fetch,
                is_single_fetch: info.is_single_fetch,
            }))
        }),
        d_fetch,
        DirectTier::None,
        false,
        false,
    ),
    BuiltinSpec::full("websearch", Some(|c, _, _| Some(Rc::new(WebsearchCommand { stats: c.stats.clone() }))), d_websearch, DirectTier::None, false, false),
    BuiltinSpec::full("mkdir", Some(|c, _, _| Some(Rc::new(GuardedMkdirCommand { ctx: c.clone() }))), d_mkdir, DirectTier::None, false, false),
    BuiltinSpec::full("rm", Some(|c, _, _| Some(Rc::new(GuardedRmCommand { ctx: c.clone() }))), d_rm, DirectTier::None, false, false),
    BuiltinSpec::full("cp", Some(|c, _, _| Some(Rc::new(GuardedCpCommand { ctx: c.clone() }))), d_cp, DirectTier::None, false, false),
    BuiltinSpec::full("mv", Some(|c, _, _| Some(Rc::new(GuardedMvCommand { ctx: c.clone() }))), d_mv, DirectTier::None, false, false),
    BuiltinSpec::deno_only("unset", Some(|c, _, _| Some(Rc::new(WindowsUnsetCommand { stats: c.stats.clone() }))), false, true),
    BuiltinSpec::deno_only(
        "cd",
        Some(|c, _, _| Some(Rc::new(GuardedCdCommand { stats: c.stats.clone(), root: c.root.clone() }) as Rc<dyn ShellCommand>)),
        false,
        true,
    ),
    BuiltinSpec::deno_only(
        "export",
        Some(|c, _, _| c.root.as_ref().map(|_| Rc::new(GuardedExportCommand { stats: c.stats.clone() }) as Rc<dyn ShellCommand>)),
        false,
        true,
    ),
    BuiltinSpec::full(
        "test",
        Some(|c, _, _| Some(Rc::new(GuardedTestCommand { ctx: c.clone() }) as Rc<dyn ShellCommand>)),
        d_test,
        DirectTier::None,
        false,
        true,
    ),
    BuiltinSpec::full(
        "echo",
        Some(|c, _, _| Some(Rc::new(EchoCommand { ctx: c.clone() }))),
        d_echo,
        DirectTier::Instant,
        false,
        true,
    ),
    BuiltinSpec::full("true", None, d_true, DirectTier::Instant, true, true),
    BuiltinSpec::full("false", None, d_false, DirectTier::Instant, true, true),
    BuiltinSpec::full(":", None, d_true, DirectTier::Instant, true, true),
    BuiltinSpec::full(
        "pwd",
        Some(|c, _, _| Some(Rc::new(PwdCommand { ctx: c.clone() }))),
        d_pwd,
        DirectTier::Instant,
        true,
        true,
    ),
    BuiltinSpec::deno_only("exit", None, false, true),
    BuiltinSpec::deno_only("set", None, false, true),
    BuiltinSpec::deno_only("shopt", None, false, true),
    BuiltinSpec::full("sleep", None, d_sleep, DirectTier::None, true, true),
    BuiltinSpec::full("md5sum", Some(|c, _, _| Some(Rc::new(HashCommand { algo: HashAlgo::Md5, ctx: c.clone() }))), d_hash, DirectTier::Fast, false, false),
    BuiltinSpec::full("sha1sum", Some(|c, _, _| Some(Rc::new(HashCommand { algo: HashAlgo::Sha1, ctx: c.clone() }))), d_hash, DirectTier::Fast, false, false),
    BuiltinSpec::full("sha256sum", Some(|c, _, _| Some(Rc::new(HashCommand { algo: HashAlgo::Sha256, ctx: c.clone() }))), d_hash, DirectTier::Fast, false, false),
    BuiltinSpec::full("sha384sum", Some(|c, _, _| Some(Rc::new(HashCommand { algo: HashAlgo::Sha384, ctx: c.clone() }))), d_hash, DirectTier::Fast, false, false),
    BuiltinSpec::full("sha512sum", Some(|c, _, _| Some(Rc::new(HashCommand { algo: HashAlgo::Sha512, ctx: c.clone() }))), d_hash, DirectTier::Fast, false, false),
];

fn lookup_builtin(name: &str) -> Option<&'static BuiltinSpec> {
    let lower = name.to_ascii_lowercase();
    BUILTIN_REGISTRY.iter().find(|b| b.name == lower)
}

pub fn is_builtin_name(name: &str) -> bool {
    lookup_builtin(name).is_some()
}

pub(super) fn is_control_flow_builtin(name: &str, has_root: bool) -> bool {
    match lookup_builtin(name) {
        Some(spec) => {
            if spec.name == "export" {
                !has_root
            } else {
                spec.deno_factory.is_none()
            }
        }
        None => false,
    }
}

fn parse_no_builtin_opt_out(raw: &str, name: &str) -> bool {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed == "0"
        || trimmed.eq_ignore_ascii_case("false")
        || trimmed.eq_ignore_ascii_case("no")
    {
        return false;
    }
    if trimmed == "1" || trimmed == "*" || trimmed.eq_ignore_ascii_case("all") {
        return true;
    }
    trimmed
        .split(',')
        .any(|part| part.trim().eq_ignore_ascii_case(name))
}

pub(crate) fn lookup_env_ci<'a>(env: &'a HashMap<OsString, OsString>, key: &str) -> Option<&'a OsString> {
    env.iter()
        .find(|(k, _)| k.to_string_lossy().eq_ignore_ascii_case(key))
        .map(|(_, v)| v)
}

/// `FASTSH_NO_BUILTIN` opt-out check. Always `false` under `--root`
/// (`has_root`): the opt-out would hand the command to an external binary
/// that bypasses every built-in path fence.
fn is_builtin_opted_out_env(
    spec: &BuiltinSpec,
    env: Option<&HashMap<OsString, OsString>>,
    has_root: bool,
) -> bool {
    if has_root || spec.control_flow {
        return false;
    }
    let val_opt = match env {
        Some(map) => lookup_env_ci(map, "FASTSH_NO_BUILTIN").map(|v| v.to_string_lossy().into_owned()),
        None => std::env::var_os("FASTSH_NO_BUILTIN").map(|v| v.to_string_lossy().into_owned()),
    };
    val_opt.is_some_and(|v| parse_no_builtin_opt_out(&v, spec.name))
}

fn is_builtin_opted_out_state(spec: &BuiltinSpec, state: &ShellState, has_root: bool) -> bool {
    if has_root || spec.control_flow {
        return false;
    }
    state
        .get_var(OsStr::new("FASTSH_NO_BUILTIN"))
        .map(|v| v.to_string_lossy())
        .is_some_and(|v| parse_no_builtin_opt_out(&v, spec.name))
}

struct OptOutBuiltinCommand {
    spec: &'static BuiltinSpec,
    builtin: Rc<dyn ShellCommand>,
    ctx: ExecCtx,
    deadline: Option<Instant>,
}

fn check_unsupported_flag_for_fallback(name: &str, args: &[String]) -> Option<String> {
    if name == "find" {
        return super::search::check_find_unsupported_expr(args);
    }
    let (specs, opts): (&[FlagSpec], ParseOptions) = match name {
        "rg" => (super::search::RG_FLAGS, ParseOptions::default()),
        "grep" => (super::search::GREP_FLAGS, ParseOptions::default()),
        "fd" => (super::search::FD_FLAGS, ParseOptions::default()),
        "ls" => (super::fs_ops::LS_FLAGS, ParseOptions::default()),
        "cat" => (super::fs_ops::CAT_FLAGS, ParseOptions::default()),
        "head" | "tail" => (
            super::fs_ops::HEAD_TAIL_FLAGS,
            ParseOptions {
                allow_dash_number: true,
                ..Default::default()
            },
        ),
        "wc" => (super::fs_ops::WC_FLAGS, ParseOptions::default()),
        "sort" => (super::text_ops::SORT_FLAGS, ParseOptions::default()),
        "uniq" => (super::text_ops::UNIQ_FLAGS, ParseOptions::default()),
        "sed" => (super::text_ops::SED_FLAGS, ParseOptions::default()),
        "diff" => (super::text_ops::DIFF_FLAGS, ParseOptions::default()),
        "cut" => (crate::builtins_text::CUT_SPECS, ParseOptions::default()),
        "tr" => (crate::builtins_text::TR_SPECS, ParseOptions::default()),
        "nl" => (crate::builtins_text::NL_SPECS, ParseOptions::default()),
        "stat" => (crate::builtins_text::STAT_SPECS, ParseOptions::default()),
        "du" => (crate::builtins_text::DU_SPECS, ParseOptions::default()),
        "basename" | "dirname" | "realpath" => {
            (crate::builtins_text::PATH_UTIL_SPECS, ParseOptions::default())
        }
        "awk" => (
            crate::builtins_text::AWK_SPECS,
            ParseOptions {
                stop_at_first_positional: true,
                ..Default::default()
            },
        ),
        "xargs" => (
            crate::builtins_text::XARGS_SPECS,
            ParseOptions {
                stop_at_first_positional: true,
                ..Default::default()
            },
        ),
        "jq" => (crate::builtins_code::JQ_SPECS, ParseOptions::default()),
        "iconv" => (crate::encoding::ICONV_SPECS, ParseOptions::default()),
        "md5sum" | "sha1sum" | "sha256sum" | "sha384sum" | "sha512sum" => {
            (crate::hash_ops::HASH_FLAGS, ParseOptions::default())
        }
        _ => return None,
    };
    match PosixArgParser::parse(name, specs, args, opts) {
        Err(msg) if msg.contains("unsupported flag") => Some(msg),
        Ok(_) if name == "jq" => crate::builtins_code::jq_unsupported_filter_reason(args),
        _ => None,
    }
}

fn is_unsupported_flag_fallback_allowed(name: &str, ctx: &ExecCtx) -> bool {
    ctx.root.is_none()
        && matches!(
            name,
            "rg" | "grep"
                | "fd"
                | "find"
                | "ls"
                | "cat"
                | "head"
                | "tail"
                | "wc"
                | "sort"
                | "uniq"
                | "sed"
                | "diff"
                | "cut"
                | "tr"
                | "xargs"
                | "nl"
                | "stat"
                | "du"
                | "basename"
                | "dirname"
                | "realpath"
                | "awk"
                | "jq"
                | "iconv"
                | "md5sum"
                | "sha1sum"
                | "sha256sum"
                | "sha384sum"
                | "sha512sum"
        )
}

pub(super) fn is_windows_inbox_trap(exe: &Path) -> bool {
    let lower = exe.to_string_lossy().to_ascii_lowercase().replace('/', "\\");
    lower.contains("\\windows\\system32\\") || lower.contains("\\windows\\syswow64\\")
}

/// Resolves the external binary a rejected built-in invocation may fall back
/// to. `Err` carries a short, path-free reason suitable for stderr.
fn resolve_safe_external_fallback(
    name: &str,
    cwd: &Path,
    env: &HashMap<OsString, OsString>,
    ctx: &ExecCtx,
) -> Result<PathBuf, &'static str> {
    if ctx.root.is_some() {
        return Err("external fallback disabled by --root");
    }
    if !is_unsupported_flag_fallback_allowed(name, ctx) {
        return Err("external fallback unavailable for this command");
    }
    let exe = runner_win::resolve_executable(OsStr::new(name), cwd, env)
        .map_err(|_| "no host executable found on PATH")?;
    if is_windows_inbox_trap(&exe) {
        return Err("external fallback blocked for a Windows system executable");
    }
    if let Ok(self_exe) = std::env::current_exe() {
        if exe
            .to_string_lossy()
            .eq_ignore_ascii_case(&self_exe.to_string_lossy())
        {
            return Err("external fallback would invoke fastsh itself");
        }
    }
    Ok(exe)
}

impl ShellCommand for OptOutBuiltinCommand {
    fn execute(&self, context: ShellCommandContext) -> LocalBoxFuture<'static, ExecuteResult> {
        self.ctx.record_fallback_from_env(context.state.env_vars());
        if is_builtin_opted_out_state(self.spec, &context.state, self.ctx.root.is_some()) {
            return ExternalWinCommand {
                command_name: self.spec.name.to_string(),
                ctx: self.ctx.clone(),
                deadline: self.deadline,
                resolved_exe: None,
            }
            .execute(context);
        }
        let arg_strs = arg_strings(&context.args);
        let Some(reason) = check_unsupported_flag_for_fallback(self.spec.name, &arg_strs) else {
            return self.builtin.execute(context);
        };
        // #154: the PATH probe walks the file system, so it runs off the LocalSet;
        // the resolved path is handed to `ExternalWinCommand` (no second lookup).
        let name = self.spec.name;
        let cwd = context.state.cwd().clone();
        let env = context.state.env_vars().clone();
        let ctx = self.ctx.clone();
        let deadline = self.deadline;
        let builtin = self.builtin.clone();
        async move {
            let probe_ctx = ctx.clone();
            let probe = tokio::task::spawn_blocking(move || {
                resolve_safe_external_fallback(name, &cwd, &env, &probe_ctx)
            })
            .await
            .unwrap_or(Err("external fallback lookup failed"));
            match probe {
                Ok(exe) => {
                    let msg = format!("[fastsh: {reason} — falling back to external '{name}']\n");
                    write_pipes_async(
                        ShellPipeWriter::null(),
                        context.stderr.clone(),
                        Vec::new(),
                        msg.into_bytes(),
                    )
                    .await;
                    ExternalWinCommand {
                        command_name: name.to_string(),
                        ctx,
                        deadline,
                        resolved_exe: Some(exe),
                    }
                    .execute(context)
                    .await
                }
                Err(why) => {
                    let stderr = context.stderr.clone();
                    let result = builtin.execute(context).await;
                    write_pipes_async(
                        ShellPipeWriter::null(),
                        stderr,
                        Vec::new(),
                        fallback_reason_note(name, why).into_bytes(),
                    )
                    .await;
                    result
                }
            }
        }
        .boxed_local()
    }
}

struct ArithCommand {
    ctx: ExecCtx,
}

impl ShellCommand for ArithCommand {
    fn execute(&self, context: ShellCommandContext) -> LocalBoxFuture<'static, ExecuteResult> {
        self.ctx.stats.used_builtin.store(true, Ordering::Relaxed);
        let expr = arg_strings(&context.args).join(" ");
        let res = eval_arith_expr(&expr, &|name| {
            context
                .state
                .get_var(OsStr::new(name))
                .map(|v| v.to_string_lossy().into_owned())
        });
        let (code, out, err) = match res {
            Ok(val) => (0, format!("{val}\n").into_bytes(), Vec::new()),
            Err(msg) => {
                self.ctx.stats.arith_failed.store(true, Ordering::Relaxed);
                (1, Vec::new(), format!("arithmetic error: {msg}\n").into_bytes())
            }
        };
        let stdout = context.stdout;
        let stderr = context.stderr;
        async move {
            write_pipes_async(stdout, stderr, out, err).await;
            ExecuteResult::from_exit_code(code)
        }
        .boxed_local()
    }
}

fn canon_var_name(name: &str) -> OsString {
    if cfg!(windows) {
        OsString::from(name.to_ascii_uppercase())
    } else {
        OsString::from(name)
    }
}

fn trim_trailing_cmd_newlines(mut data: Vec<u8>) -> Vec<u8> {
    while data.last() == Some(&b'\n') {
        data.pop();
        if data.last() == Some(&b'\r') {
            data.pop();
        }
    }
    data
}

fn bytes_to_os_string(data: Vec<u8>) -> OsString {
    match String::from_utf8(data) {
        Ok(s) => OsString::from(s),
        Err(e) => OsString::from(String::from_utf8_lossy(e.as_bytes()).into_owned()),
    }
}

const MAX_WORD_BRACE_EXPANSIONS: usize = 4096;

fn expand_word_braces(parts: Vec<WordPart>) -> Result<Vec<Vec<WordPart>>, String> {
    expand_word_braces_depth(parts, 0)
}

fn expand_word_braces_depth(
    parts: Vec<WordPart>,
    depth: usize,
) -> Result<Vec<Vec<WordPart>>, String> {
    if depth > MAX_SHELL_NEST_DEPTH {
        return Err(format!(
            "shell parse error: brace expansion nesting exceeds maximum depth ({MAX_SHELL_NEST_DEPTH})"
        ));
    }
    let mut results: Vec<Vec<WordPart>> = vec![Vec::new()];
    for part in parts {
        match part {
            WordPart::Brace(alternatives) => {
                let mut expanded: Vec<Vec<WordPart>> = Vec::new();
                for w in alternatives {
                    let sub = expand_word_braces_depth(w.into_parts(), depth + 1)?;
                    let remaining = MAX_WORD_BRACE_EXPANSIONS.saturating_sub(expanded.len());
                    if remaining == 0 {
                        break;
                    }
                    expanded.extend(sub.into_iter().take(remaining));
                }
                if expanded.is_empty() {
                    continue;
                }
                let cap = results
                    .len()
                    .saturating_mul(expanded.len())
                    .min(MAX_WORD_BRACE_EXPANSIONS);
                let mut next = Vec::with_capacity(cap);
                'outer: for prefix in &results {
                    for alt in &expanded {
                        if next.len() >= MAX_WORD_BRACE_EXPANSIONS {
                            break 'outer;
                        }
                        let mut combined = Vec::with_capacity(prefix.len() + alt.len());
                        combined.extend(prefix.iter().cloned());
                        combined.extend(alt.iter().cloned());
                        next.push(combined);
                    }
                }
                results = next;
            }
            other => {
                for r in &mut results {
                    r.push(other.clone());
                }
            }
        }
    }
    Ok(results)
}

fn split_ifs_fields(raw: &str) -> (Vec<String>, bool, bool) {
    let is_ws = |c: char| matches!(c, ' ' | '\t' | '\n' | '\r');
    let leading_ws = raw.chars().next().is_some_and(is_ws);
    let trailing_ws = raw.chars().next_back().is_some_and(is_ws);
    let fields: Vec<String> = raw
        .split(is_ws)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .collect();
    (fields, leading_ws, trailing_ws)
}

#[derive(Clone)]
enum EvalTextPart {
    Quoted(OsString),
    Text(OsString),
}

impl EvalTextPart {
    fn as_os(&self) -> &OsStr {
        match self {
            EvalTextPart::Quoted(s) | EvalTextPart::Text(s) => s,
        }
    }
}

fn text_parts_concat(parts: Vec<EvalTextPart>) -> OsString {
    let mut out = OsString::with_capacity(parts.iter().map(|p| p.as_os().len()).sum());
    for p in parts {
        out.push(p.as_os());
    }
    out
}

/// Glob-expands one unquoted word. The no-glob fast path stays inline; the
/// directory walk (and the `--root` checks) run on the blocking pool so the
/// LocalSet never touches the filesystem (AGENTS.md invariant #6).
async fn expand_unquoted_glob(
    state: &ShellState,
    text_parts: Vec<EvalTextPart>,
    no_glob: bool,
    root: Option<&Path>,
) -> Result<Vec<OsString>, String> {
    if no_glob
        || !text_parts.iter().any(|p| match p {
            EvalTextPart::Quoted(_) => false,
            EvalTextPart::Text(t) => t
                .to_str()
                .is_some_and(|s| s.chars().any(|c| matches!(c, '?' | '*' | '['))),
        })
    {
        return Ok(vec![text_parts_concat(text_parts)]);
    }

    let mut current_text = String::new();
    for part in text_parts {
        match part {
            EvalTextPart::Quoted(text) => {
                let s = text
                    .to_str()
                    .ok_or_else(|| "glob: pattern part was not valid utf-8".to_string())?;
                for c in s.chars() {
                    if matches!(c, '?' | '*' | '[' | ']') {
                        current_text.push('[');
                        current_text.push(c);
                        current_text.push(']');
                    } else {
                        current_text.push(c);
                    }
                }
            }
            EvalTextPart::Text(text) => {
                let s = text
                    .to_str()
                    .ok_or_else(|| "glob: pattern part was not valid utf-8".to_string())?;
                current_text.push_str(s);
            }
        }
    }

    let cwd = state.cwd().clone();
    let options = state.shell_options();
    let root = root.map(Path::to_path_buf);
    tokio::task::spawn_blocking(move || {
        glob_expand_blocking(current_text, &cwd, options, root.as_deref())
    })
    .await
    .map_err(|e| format!("glob: expansion task failed: {e}"))?
}

/// `--root` pre-check for an unquoted glob pattern: no `..` segment, and the
/// static directory prefix (everything up to the last separator before the
/// first glob metachar) must resolve inside the root. The separator is kept,
/// so `/*` checks the drive root and `C:/*` checks `C:/`, never the cwd or the
/// drive-relative `C:`. `clean_root` must already be canonical.
fn check_glob_pattern_within_root(
    pattern_text: &str,
    cwd: &Path,
    clean_root: &Path,
) -> Result<(), String> {
    if pattern_text.split(['/', '\\']).any(|seg| seg == "..") {
        return Err(format!(
            "[blocked by --root: glob pattern '{pattern_text}' traverses a parent directory]"
        ));
    }
    let first_glob = pattern_text.find(['*', '?', '[']).unwrap_or(pattern_text.len());
    let static_part = &pattern_text[..first_glob];
    let base = match static_part.rfind(['/', '\\']) {
        Some(idx) => resolve_arg_path(cwd, &static_part[..=idx]),
        None => cwd.to_path_buf(),
    };
    check_path_within_clean_root(clean_root, &base, PathAccess::Read).map(|_| ())
}

fn glob_expand_blocking(
    current_text: String,
    cwd: &Path,
    options: ShellOptions,
    root: Option<&Path>,
) -> Result<Vec<OsString>, String> {
    let is_abs = Path::new(&current_text).is_absolute();
    let pattern_text = if !options.contains(ShellOptions::GLOBSTAR) && current_text.contains("**") {
        let mut res = current_text.clone();
        while res.contains("**") {
            res = res.replace("**", "*");
        }
        res
    } else {
        current_text.clone()
    };
    let mut has_glob_seg = false;
    let mut all_glob_segs_dot = true;
    for seg in pattern_text.split(['/', '\\']) {
        if seg.chars().any(|c| matches!(c, '?' | '*' | '[')) {
            has_glob_seg = true;
            if !seg.starts_with('.') {
                all_glob_segs_dot = false;
                break;
            }
        }
    }
    // Canonical root, computed once for the static-prefix check and the
    // per-match post-filter (a match can still escape via a junction).
    let clean_root = match root {
        Some(r) => {
            let clean = canonicalize_clean(r).map_err(|_| blocked_root_err())?;
            check_glob_pattern_within_root(&pattern_text, cwd, &clean)?;
            Some(clean)
        }
        None => None,
    };
    let pattern = if is_abs {
        pattern_text
    } else {
        format!("{}/{}", cwd.display(), pattern_text)
    };
    let opts = glob::MatchOptions {
        case_sensitive: false,
        require_literal_separator: true,
        // `glob 0.3.4` drops all dotfiles whenever `require_literal_leading_dot` is true, even for
        // patterns that explicitly start with `.` (like `.*` or `.g*`). Disable it only when every
        // glob segment explicitly begins with `.`.
        require_literal_leading_dot: !(has_glob_seg && all_glob_segs_dot),
    };
    match glob::glob_with(&pattern, opts) {
        Ok(paths) => {
            let paths: Vec<PathBuf> = paths
                .into_iter()
                .filter_map(Result::ok)
                .filter(|p| {
                    clean_root.as_deref().is_none_or(|cr| {
                        check_path_within_clean_root(cr, p, PathAccess::Read).is_ok()
                    })
                })
                .collect();
            if paths.is_empty() {
                if options.contains(ShellOptions::FAILGLOB) {
                    Err(format!("glob: no matches found '{pattern}'"))
                } else if options.contains(ShellOptions::NULLGLOB) {
                    Ok(Vec::new())
                } else {
                    Ok(vec![current_text.into()])
                }
            } else if is_abs {
                Ok(paths.into_iter().map(|p| p.into_os_string()).collect())
            } else {
                Ok(paths
                    .into_iter()
                    .map(|p| {
                        p.strip_prefix(cwd)
                            .map(|rel| {
                                if rel.as_os_str().is_empty() {
                                    OsString::from(".")
                                } else {
                                    rel.to_path_buf().into_os_string()
                                }
                            })
                            .unwrap_or_else(|_| p.into_os_string())
                    })
                    .collect())
            }
        }
        Err(err) => {
            if options.contains(ShellOptions::FAILGLOB) {
                Err(format!("glob: no matches found '{pattern}'. {err}"))
            } else if options.contains(ShellOptions::NULLGLOB) {
                Ok(Vec::new())
            } else {
                Ok(vec![current_text.into()])
            }
        }
    }
}

tokio::task_local! {
    // Exit status of the last user command substitution evaluated inside a
    // `with_sub_status` scope (bare assignments like `x=$(false)`).
    static LAST_SUB_STATUS: std::cell::Cell<Option<i32>>;
}

async fn with_sub_status<F: std::future::Future>(fut: F) -> (F::Output, Option<i32>) {
    LAST_SUB_STATUS
        .scope(std::cell::Cell::new(None), async move {
            let out = fut.await;
            (out, LAST_SUB_STATUS.with(|s| s.get()))
        })
        .await
}

fn execute_sub_raw<'a>(
    sub: SequentialList,
    state: &'a ShellState,
    stdin: ShellPipeReader,
    stderr: ShellPipeWriter,
    table: &'a RewriteTable,
    root: Option<&'a Path>,
) -> LocalBoxFuture<'a, Result<OsString, String>> {
    Box::pin(async move {
        let mut list = sub;
        let is_arith = is_arith_subst_list(&list);
        uppercase_var_names(&mut list);
        rewrite_shell_words_into(&mut list, table, root.is_some());
        rewrite_dynamic_commands(&mut list);
        let (stdout_r, stdout_w) = pipe();
        let out_handle = tokio::task::spawn_blocking(move || {
            let mut buf = Vec::new();
            let _ = stdout_r.pipe_to(&mut buf);
            buf
        });
        let code =
            execute_with_pipes(list, state.with_child_signal(), stdin, stdout_w, stderr).await;
        // Arithmetic expansion `$((...))` is lowered to `$(__fastsh_arith ...)`, so a
        // succeeding arithmetic expansion must not clobber an earlier `$(...)` exit status.
        if !is_arith || code != 0 {
            let _ = LAST_SUB_STATUS.try_with(|s| s.set(Some(code)));
        }
        let data = trim_trailing_cmd_newlines(out_handle.await.unwrap_or_default());
        Ok(bytes_to_os_string(data))
    })
}

#[allow(clippy::too_many_arguments)]
fn eval_param_sub_snippet<'a>(
    snippet: String,
    state: &'a mut ShellState,
    changes: &'a mut Vec<EnvChange>,
    stdin: ShellPipeReader,
    stderr: ShellPipeWriter,
    table: &'a RewriteTable,
    root: Option<&'a Path>,
    depth: usize,
) -> LocalBoxFuture<'a, Result<String, String>> {
    eval_word_snippet(
        snippet, true, state, changes, stdin, stderr, table, root, depth,
    )
}

/// Parses `snippet` as ONE shell word (wrapped in double quotes when `in_dq`),
/// `--root`-fences every command inside it off the LocalSet, and expands it
/// without word splitting or globbing. Shared by `${...}` bodies, unquoted
/// heredoc expansions, and `<<<word` herestrings.
#[allow(clippy::too_many_arguments)]
fn eval_word_snippet<'a>(
    snippet: String,
    in_dq: bool,
    state: &'a mut ShellState,
    changes: &'a mut Vec<EnvChange>,
    stdin: ShellPipeReader,
    stderr: ShellPipeWriter,
    table: &'a RewriteTable,
    root: Option<&'a Path>,
    depth: usize,
) -> LocalBoxFuture<'a, Result<String, String>> {
    Box::pin(async move {
        if depth > MAX_SHELL_NEST_DEPTH {
            return Err(format!(
                "shell parse error: parameter expansion nesting exceeds maximum depth ({MAX_SHELL_NEST_DEPTH})"
            ));
        }
        validate_shell_complexity(&snippet)?;
        let p1 = preprocess_command_cow(&snippet);
        let p_mr = preprocess_multiple_redirects(&p1, table)?;
        let p2 = preprocess_param_expansions(&p_mr)?;
        let p3 = preprocess_arithmetic(&p2)?;
        let dummy = if in_dq {
            format!("__w \"{p3}\"")
        } else {
            format!("__w {p3}")
        };
        validate_shell_complexity(&dummy)?;
        let mut parsed =
            parser::parse(&dummy).map_err(|e| format!("shell parse error: {e}"))?;
        uppercase_var_names(&mut parsed);
        if let Some(r) = root {
            // `${...}` bodies reach the shell hex-encoded, so the top-level
            // --root AST walk never saw the commands inside them: fence them
            // here before anything runs. The walk canonicalizes paths, so it
            // runs off the LocalSet (AGENTS.md invariant #6).
            let walk_list = parsed.clone();
            let walk_cwd = state.cwd().clone();
            let walk_root = r.to_path_buf();
            let walk_table = table.clone();
            tokio::task::spawn_blocking(move || {
                let mut info = AstWalkInfo::default();
                collect_ast_commands(
                    &walk_list,
                    &walk_cwd,
                    Some(&walk_root),
                    &walk_table,
                    &mut info,
                )
            })
            .await
            .map_err(|e| format!("parameter expansion root check failed: {e}"))??;
        }
        let Some(first_item) = parsed.items.pop() else {
            return Ok(String::new());
        };
        let deno_task_shell::parser::Sequence::Pipeline(p) = first_item.sequence else {
            return Ok(String::new());
        };
        let deno_task_shell::parser::PipelineInner::Command(c) = p.inner else {
            return Ok(String::new());
        };
        let deno_task_shell::parser::CommandInner::Simple(mut s) = c.inner else {
            return Ok(String::new());
        };
        if s.args.len() < 2 {
            return Ok(String::new());
        }
        let w = s.args.swap_remove(1);
        let evaluated = eval_word_parts_bash(
            w.into_parts(),
            true,
            true,
            state,
            changes,
            stdin,
            stderr,
            table,
            root,
            depth + 1,
        )
        .await?;
        let mut out = String::new();
        for item in evaluated {
            out.push_str(&item.to_string_lossy());
        }
        Ok(out)
    })
}

fn push_param_text(out: &mut String, text: &str, glob_literal: bool) {
    if !glob_literal {
        out.push_str(text);
        return;
    }
    for ch in text.chars() {
        if matches!(ch, '*' | '?' | '[' | ']' | '\\') {
            out.push('\\');
        }
        out.push(ch);
    }
}

#[allow(clippy::too_many_arguments)]
fn eval_param_word_str<'a>(
    word: &'a str,
    outer_dq: bool,
    preserve_glob_escapes: bool,
    state: &'a mut ShellState,
    changes: &'a mut Vec<EnvChange>,
    stdin: ShellPipeReader,
    stderr: ShellPipeWriter,
    table: &'a RewriteTable,
    root: Option<&'a Path>,
    depth: usize,
) -> LocalBoxFuture<'a, Result<String, String>> {
    Box::pin(async move {
        if depth > MAX_SHELL_NEST_DEPTH {
            return Err(format!(
                "shell parse error: parameter expansion nesting exceeds maximum depth ({MAX_SHELL_NEST_DEPTH})"
            ));
        }
        if word.is_empty() {
            return Ok(String::new());
        }
        let bytes = word.as_bytes();
        let mut out = String::with_capacity(word.len());
        let mut i = 0usize;
        let mut in_sq = false;
        let mut in_dq = false;

        while i < bytes.len() {
            let b = bytes[i];
            if in_sq {
                let ch = word[i..].chars().next().unwrap();
                i += ch.len_utf8();
                if ch == '\'' {
                    in_sq = false;
                } else {
                    let mut buf = [0u8; 4];
                    push_param_text(&mut out, ch.encode_utf8(&mut buf), preserve_glob_escapes);
                }
                continue;
            }
            if b == b'\\' && i + 1 < bytes.len() {
                let next_b = bytes[i + 1];
                let next_ch = word[i + 1..].chars().next().unwrap();
                if outer_dq || in_dq {
                    let quoted_lit = preserve_glob_escapes && in_dq;
                    let mut buf = [0u8; 4];
                    let next_str: &str = next_ch.encode_utf8(&mut buf);
                    if matches!(next_b, b'$' | b'`' | b'"' | b'\\' | b'}') {
                        if preserve_glob_escapes {
                            push_param_text(&mut out, next_str, true);
                        } else {
                            out.push(next_ch);
                        }
                    } else if next_b != b'\n' {
                        if quoted_lit {
                            push_param_text(&mut out, "\\", true);
                            push_param_text(&mut out, next_str, true);
                        } else {
                            out.push('\\');
                            out.push(next_ch);
                        }
                    }
                } else {
                    if preserve_glob_escapes {
                        out.push('\\');
                    }
                    out.push(next_ch);
                }
                i += 1 + next_ch.len_utf8();
                continue;
            }
            if b == b'\'' && !outer_dq && !in_dq {
                in_sq = true;
                i += 1;
                continue;
            }
            if b == b'"' {
                in_dq = !in_dq;
                i += 1;
                continue;
            }
            if i == 0
                && !outer_dq
                && !in_dq
                && b == b'~'
                && matches!(bytes.get(1).copied(), None | Some(b'/'))
            {
                if let Some(home) = dirs_home_for_state(state) {
                    push_param_text(&mut out, &home.to_string_lossy(), preserve_glob_escapes);
                } else {
                    out.push('~');
                }
                i += 1;
                continue;
            }
            if bytes[i..].starts_with(b"$((") {
                let end = find_arith_close(word, i).ok_or_else(|| {
                    "shell parse error: unclosed arithmetic expansion `$(()`".to_string()
                })?;
                let val = eval_param_sub_snippet(
                    word[i..end].to_string(),
                    state,
                    changes,
                    stdin.clone(),
                    stderr.clone(),
                    table,
                    root,
                    depth + 1,
                )
                .await?;
                push_param_text(&mut out, &val, preserve_glob_escapes && in_dq);
                i = end;
                continue;
            }
            if bytes[i..].starts_with(b"$(") {
                let end = find_cmd_subst_close(word, i + 1).ok_or_else(|| {
                    "shell parse error: unclosed command substitution `$()`".to_string()
                })?;
                let val = eval_param_sub_snippet(
                    word[i..end].to_string(),
                    state,
                    changes,
                    stdin.clone(),
                    stderr.clone(),
                    table,
                    root,
                    depth + 1,
                )
                .await?;
                push_param_text(&mut out, &val, preserve_glob_escapes && in_dq);
                i = end;
                continue;
            }
            if bytes[i..].starts_with(b"${") {
                let eff_dq = outer_dq || in_dq;
                let end = find_param_close(word, i, eff_dq).ok_or_else(|| {
                    "shell parse error: unclosed parameter expansion `${`".to_string()
                })?;
                let val = eval_param_body(
                    &word[i + 2..end - 1],
                    eff_dq,
                    state,
                    changes,
                    stdin.clone(),
                    stderr.clone(),
                    table,
                    root,
                    depth + 1,
                )
                .await?;
                push_param_text(&mut out, &val.to_string_lossy(), preserve_glob_escapes && in_dq);
                i = end;
                continue;
            }
            if b == b'`' {
                let mut j = i + 1;
                let mut was_escape = false;
                let mut closed = None;
                while j < bytes.len() {
                    let c = bytes[j];
                    if c == b'`' && !was_escape {
                        closed = Some(j);
                        break;
                    }
                    was_escape = !was_escape && c == b'\\';
                    j += 1;
                }
                let Some(end) = closed else {
                    return Err("shell parse error: unclosed backtick command substitution".to_string());
                };
                let inner = unescape_backtick_body(&word[i + 1..end], outer_dq || in_dq);
                let val = eval_param_sub_snippet(
                    format!("$({inner})"),
                    state,
                    changes,
                    stdin.clone(),
                    stderr.clone(),
                    table,
                    root,
                    depth + 1,
                )
                .await?;
                push_param_text(&mut out, &val, preserve_glob_escapes && in_dq);
                i = end + 1;
                continue;
            }
            if b == b'$' {
                if bytes.get(i + 1) == Some(&b'?') {
                    if let Some(val) = state.get_var(OsStr::new("?")) {
                        push_param_text(
                            &mut out,
                            &val.to_string_lossy(),
                            preserve_glob_escapes && in_dq,
                        );
                    }
                    i += 2;
                    continue;
                }
                if let Some(&first) = bytes.get(i + 1) {
                    if first.is_ascii_alphabetic() || first == b'_' {
                        let start = i + 1;
                        let mut end = start + 1;
                        while end < bytes.len()
                            && (bytes[end].is_ascii_alphanumeric() || bytes[end] == b'_')
                        {
                            end += 1;
                        }
                        let name = &word[start..end];
                        if let Some(val) = state
                            .get_var(&canon_var_name(name))
                            .or_else(|| state.get_var(OsStr::new(name)))
                        {
                            push_param_text(
                                &mut out,
                                &val.to_string_lossy(),
                                preserve_glob_escapes && in_dq,
                            );
                        }
                        i = end;
                        continue;
                    }
                }
                out.push('$');
                i += 1;
                continue;
            }
            let ch = word[i..].chars().next().unwrap();
            let mut buf = [0u8; 4];
            push_param_text(&mut out, ch.encode_utf8(&mut buf), preserve_glob_escapes && in_dq);
            i += ch.len_utf8();
        }
        Ok(out)
    })
}

#[allow(clippy::too_many_arguments)]
fn eval_param_body<'a>(
    body: &'a str,
    outer_dq: bool,
    state: &'a mut ShellState,
    changes: &'a mut Vec<EnvChange>,
    stdin: ShellPipeReader,
    stderr: ShellPipeWriter,
    table: &'a RewriteTable,
    root: Option<&'a Path>,
    depth: usize,
) -> LocalBoxFuture<'a, Result<OsString, String>> {
    Box::pin(async move {
        if depth > MAX_SHELL_NEST_DEPTH {
            return Err(format!(
                "shell parse error: parameter expansion nesting exceeds maximum depth ({MAX_SHELL_NEST_DEPTH})"
            ));
        }
        let spec = parse_param_spec(body)?;
        let raw_val = state
            .get_var(OsStr::new(spec.var))
            .map(|v| v.to_string_lossy().into_owned());
        let is_set = |colon: bool| match &raw_val {
            None => false,
            Some(v) => !colon || !v.is_empty(),
        };
        let res = match spec.op {
            ParamOp::Value => raw_val.unwrap_or_default(),
            ParamOp::Len => raw_val.map_or(0, |v| v.chars().count()).to_string(),
            ParamOp::Default { colon, word } => {
                if is_set(colon) {
                    raw_val.unwrap_or_default()
                } else {
                    eval_param_word_str(
                        word,
                        outer_dq,
                        false,
                        state,
                        changes,
                        stdin,
                        stderr,
                        table,
                        root,
                        depth + 1,
                    )
                    .await?
                }
            }
            ParamOp::Assign { colon, word } => {
                if is_set(colon) {
                    raw_val.unwrap_or_default()
                } else {
                    let val = eval_param_word_str(
                        word,
                        outer_dq,
                        false,
                        state,
                        changes,
                        stdin,
                        stderr,
                        table,
                        root,
                        depth + 1,
                    )
                    .await?;
                    let ch = EnvChange::SetShellVar(
                        canon_var_name(spec.var),
                        OsString::from(&val),
                    );
                    state.apply_change(&ch);
                    changes.push(ch);
                    val
                }
            }
            ParamOp::Alternate { colon, word } => {
                if is_set(colon) {
                    eval_param_word_str(
                        word,
                        outer_dq,
                        false,
                        state,
                        changes,
                        stdin,
                        stderr,
                        table,
                        root,
                        depth + 1,
                    )
                    .await?
                } else {
                    String::new()
                }
            }
            ParamOp::Error { colon, word } => {
                if is_set(colon) {
                    raw_val.unwrap_or_default()
                } else {
                    let msg = if word.is_empty() {
                        "parameter null or not set".to_string()
                    } else {
                        eval_param_word_str(
                            word,
                            outer_dq,
                            false,
                            state,
                            changes,
                            stdin,
                            stderr,
                            table,
                            root,
                            depth + 1,
                        )
                        .await?
                    };
                    return Err(format!("{}: {msg}", spec.var));
                }
            }
            ParamOp::StripPrefix { longest, pat } => {
                let val = raw_val.unwrap_or_default();
                let pat_val = eval_param_word_str(
                    pat,
                    outer_dq,
                    true,
                    state,
                    changes,
                    stdin,
                    stderr,
                    table,
                    root,
                    depth + 1,
                )
                .await?;
                param_glob_strip(&val, &pat_val, true, longest)
            }
            ParamOp::StripSuffix { longest, pat } => {
                let val = raw_val.unwrap_or_default();
                let pat_val = eval_param_word_str(
                    pat,
                    outer_dq,
                    true,
                    state,
                    changes,
                    stdin,
                    stderr,
                    table,
                    root,
                    depth + 1,
                )
                .await?;
                param_glob_strip(&val, &pat_val, false, longest)
            }
        };
        Ok(OsString::from(res))
    })
}

#[allow(clippy::too_many_arguments)]
fn eval_word_parts_inner_bash<'a>(
    parts: Vec<WordPart>,
    in_quotes: bool,
    no_word_split: bool,
    no_glob: bool,
    state: &'a mut ShellState,
    changes: &'a mut Vec<EnvChange>,
    stdin: ShellPipeReader,
    stderr: ShellPipeWriter,
    table: &'a RewriteTable,
    root: Option<&'a Path>,
    depth: usize,
) -> LocalBoxFuture<'a, Result<Vec<OsString>, String>> {
    Box::pin(async move {
        if depth > MAX_SHELL_NEST_DEPTH {
            return Err(format!(
                "shell parse error: word expansion nesting exceeds maximum depth ({MAX_SHELL_NEST_DEPTH})"
            ));
        }
        let mut result: Vec<OsString> = Vec::new();
        let mut current_text: Vec<EvalTextPart> = Vec::new();
        for part in parts {
            let expanded_val: Option<OsString> = match part {
                WordPart::Text(text) => {
                    if in_quotes {
                        current_text.push(EvalTextPart::Quoted(text.into()));
                    } else {
                        current_text.push(EvalTextPart::Text(text.into()));
                    }
                    None
                }
                WordPart::Variable(name) => state.get_var(OsStr::new(&name)).cloned(),
                WordPart::Tilde => {
                    let home = dirs_home_for_state(state)
                        .ok_or_else(|| "failed resolving home directory for tilde expansion".to_string())?;
                    if in_quotes {
                        current_text.push(EvalTextPart::Quoted(home));
                    } else {
                        current_text.push(EvalTextPart::Text(home));
                    }
                    None
                }
                WordPart::Command(sub) => {
                    let val = if let Some(hex) = is_param_subst_list(&sub) {
                        let (outer_dq, body) = decode_param_payload(hex)?;
                        eval_param_body(
                            &body,
                            outer_dq || in_quotes,
                            state,
                            changes,
                            stdin.clone(),
                            stderr.clone(),
                            table,
                            root,
                            depth + 1,
                        )
                        .await?
                    } else {
                        execute_sub_raw(sub, state, stdin.clone(), stderr.clone(), table, root)
                            .await?
                    };
                    Some(val)
                }
                WordPart::Quoted(inner) => {
                    let evaluated = eval_word_parts_inner_bash(
                        inner,
                        true,
                        true,
                        true,
                        state,
                        changes,
                        stdin.clone(),
                        stderr.clone(),
                        table,
                        root,
                        depth + 1,
                    )
                    .await?;
                    let mut combined = OsString::new();
                    for item in evaluated {
                        combined.push(item);
                    }
                    current_text.push(EvalTextPart::Quoted(combined));
                    None
                }
                WordPart::Brace(_) => None,
            };

            if let Some(val) = expanded_val {
                if in_quotes || no_word_split {
                    if in_quotes {
                        current_text.push(EvalTextPart::Quoted(val));
                    } else {
                        current_text.push(EvalTextPart::Text(val));
                    }
                } else {
                    let lossy = val.to_string_lossy();
                    let (fields, leading_ws, trailing_ws) = split_ifs_fields(&lossy);
                    if fields.is_empty() {
                        if leading_ws && !current_text.is_empty() {
                            result.extend(
                                expand_unquoted_glob(
                                    state,
                                    std::mem::take(&mut current_text),
                                    no_glob,
                                    root,
                                )
                                .await?,
                            );
                        }
                        continue;
                    }
                    if leading_ws && !current_text.is_empty() {
                        result.extend(
                            expand_unquoted_glob(
                                state,
                                std::mem::take(&mut current_text),
                                no_glob,
                                root,
                            )
                            .await?,
                        );
                    }
                    let n = fields.len();
                    for (idx, f) in fields.into_iter().enumerate() {
                        current_text.push(EvalTextPart::Text(f.into()));
                        if idx + 1 < n || trailing_ws {
                            result.extend(
                                expand_unquoted_glob(
                                    state,
                                    std::mem::take(&mut current_text),
                                    no_glob,
                                    root,
                                )
                                .await?,
                            );
                        }
                    }
                }
            }
        }
        if !current_text.is_empty() {
            if in_quotes || no_word_split {
                result.push(text_parts_concat(current_text));
            } else {
                result.extend(expand_unquoted_glob(state, current_text, no_glob, root).await?);
            }
        }
        Ok(result)
    })
}

fn dirs_home_for_state(state: &ShellState) -> Option<OsString> {
    if cfg!(windows) {
        state
            .get_var(OsStr::new("USERPROFILE"))
            .or_else(|| state.get_var(OsStr::new("HOME")))
            .cloned()
    } else {
        state.get_var(OsStr::new("HOME")).cloned()
    }
}

#[allow(clippy::too_many_arguments)]
fn eval_word_parts_bash<'a>(
    parts: Vec<WordPart>,
    is_assignment: bool,
    no_glob: bool,
    state: &'a mut ShellState,
    changes: &'a mut Vec<EnvChange>,
    stdin: ShellPipeReader,
    stderr: ShellPipeWriter,
    table: &'a RewriteTable,
    root: Option<&'a Path>,
    depth: usize,
) -> LocalBoxFuture<'a, Result<Vec<OsString>, String>> {
    Box::pin(async move {
        if depth > MAX_SHELL_NEST_DEPTH {
            return Err(format!(
                "shell parse error: word expansion nesting exceeds maximum depth ({MAX_SHELL_NEST_DEPTH})"
            ));
        }
        let mut all = Vec::new();
        for branch in expand_word_braces(parts)? {
            let res = eval_word_parts_inner_bash(
                branch,
                false,
                is_assignment,
                no_glob || is_assignment,
                state,
                changes,
                stdin.clone(),
                stderr.clone(),
                table,
                root,
                depth,
            )
            .await?;
            if is_assignment {
                let mut joined = OsString::new();
                for item in res {
                    joined.push(item);
                }
                all.push(joined);
            } else {
                all.extend(res);
            }
        }
        Ok(all)
    })
}

// LIFO drop order guarantees redirect `File` handles close BEFORE
// `RedirectCacheGuard` invalidates `WorkspaceCache` on every exit path.
struct RedirectCacheGuard(Vec<PathBuf>);

impl Drop for RedirectCacheGuard {
    fn drop(&mut self) {
        for path in &self.0 {
            workspace_cache::global().invalidate_file_mutation(path, true);
        }
    }
}

async fn async_err_continue(
    stdout: ShellPipeWriter,
    stderr: ShellPipeWriter,
    msg: impl Into<String>,
    code: i32,
    changes: Vec<EnvChange>,
) -> ExecuteResult {
    let mut bytes = msg.into().into_bytes();
    if !bytes.ends_with(b"\n") {
        bytes.push(b'\n');
    }
    write_pipes_async(stdout, stderr, Vec::new(), bytes).await;
    ExecuteResult::Continue(code, changes, Vec::new())
}

async fn open_input_redirect_async(
    cwd: PathBuf,
    raw_path: String,
    ctx: ExecCtx,
) -> Result<ShellPipeReader, String> {
    tokio::task::spawn_blocking(move || {
        // `resolve_path` maps every null-device spelling to `NUL` (never root-joined),
        // applies the `--root` read fence, and admits a declared `$FILE_<dep>` spill
        // file only when its canonical path is in `allowed_read_files`.
        let resolved = ctx.resolve_path(&cwd, &raw_path, PathAccess::Read)?;
        File::open(&resolved)
            .map(ShellPipeReader::from_std)
            .map_err(|err| {
                format!(
                    "error opening file for redirect ({}). {err:#}",
                    resolved.display()
                )
            })
    })
    .await
    .map_err(|e| format!("redirect open task failed: {e}"))?
}

/// Where an output redirect sends its bytes.
enum OutputRedirect {
    /// A file (or the null sink) plus the path to invalidate in the cache.
    Writer(ShellPipeWriter, Option<PathBuf>),
    /// `/dev/stdout`: the command's current stdout.
    Stdout,
    /// `/dev/stderr`: the command's current stderr.
    Stderr,
}

async fn open_output_redirect_async(
    cwd: PathBuf,
    raw_path: String,
    is_append: bool,
    root: Option<PathBuf>,
) -> Result<OutputRedirect, String> {
    if is_null_device(&raw_path) {
        return Ok(OutputRedirect::Writer(ShellPipeWriter::null(), None));
    }
    tokio::task::spawn_blocking(move || {
        // One validation point: Win32 alias / ADS / trailing dot-space targets are
        // refused with or without --root; `> dir`, `> dir/`, `> file/` fail like bash.
        let target = resolve_safe_write_target(
            &raw_path,
            &cwd,
            root.as_deref(),
            DirTargetPolicy::Error,
            NullDevicePolicy::AllowSink,
        )
        .map_err(|e| {
            if e.starts_with("[blocked by --root") {
                e
            } else {
                format!("redirect: {e}")
            }
        })?;
        let resolved = match target {
            ResolvedWriteTarget::NullSink => {
                return Ok(OutputRedirect::Writer(ShellPipeWriter::null(), None));
            }
            ResolvedWriteTarget::Stdout => return Ok(OutputRedirect::Stdout),
            ResolvedWriteTarget::Stderr => return Ok(OutputRedirect::Stderr),
            ResolvedWriteTarget::File(p) => p,
        };
        workspace_cache::global().invalidate_file_mutation(&resolved, true);
        let f = std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .append(is_append)
            .truncate(!is_append)
            .open(&resolved)
            .map_err(|err| {
                format!("error opening file for redirect ({}). {err:#}", resolved.display())
            })?;
        Ok(OutputRedirect::Writer(
            ShellPipeWriter::from_std(f),
            Some(resolved),
        ))
    })
    .await
    .map_err(|e| format!("redirect open task failed: {e}"))?
}

/// Feeds `bytes` to a fresh pipe from a detached writer thread and returns the read
/// end. The writer starts before the command runs and is never awaited, so a body
/// larger than the pipe buffer cannot deadlock; it stops on the first write error
/// (the reader exited early and closed the pipe) or once the run is aborted.
fn spawn_stdin_feeder(bytes: Vec<u8>, stats: Arc<ExecStats>) -> Result<ShellPipeReader, String> {
    let (reader, mut writer) = pipe();
    if bytes.is_empty() {
        drop(writer);
        return Ok(reader);
    }
    std::thread::Builder::new()
        .name("fastsh-heredoc".to_string())
        .spawn(move || {
            for chunk in bytes.chunks(64 * 1024) {
                if stats.abort_flag.load(Ordering::Relaxed) || writer.write_all(chunk).is_err() {
                    break;
                }
            }
            // Dropping `writer` closes the pipe: the command sees EOF.
        })
        .map_err(|e| format!("heredoc: cannot start stdin writer: {e}"))?;
    Ok(reader)
}

struct ParamCommand {
    ctx: ExecCtx,
    table: RewriteTable,
}

impl ShellCommand for ParamCommand {
    fn execute(&self, context: ShellCommandContext) -> LocalBoxFuture<'static, ExecuteResult> {
        self.ctx.stats.used_builtin.store(true, Ordering::Relaxed);
        let Some(hex) = context.args.first().and_then(|a| a.to_str()).map(str::to_string) else {
            return async move {
                async_err_continue(
                    context.stdout,
                    context.stderr,
                    "parameter expansion missing body",
                    1,
                    Vec::new(),
                )
                .await
            }
            .boxed_local();
        };
        let table = self.table.clone();
        let root = self.ctx.root.clone();
        Box::pin(async move {
            let (outer_dq, body) = match decode_param_payload(&hex) {
                Ok(b) => b,
                Err(e) => {
                    return async_err_continue(context.stdout, context.stderr, e, 1, Vec::new())
                        .await;
                }
            };
            let mut eval_state = context.state.clone();
            let mut changes = Vec::new();
            match eval_param_body(
                &body,
                outer_dq,
                &mut eval_state,
                &mut changes,
                context.stdin,
                context.stderr.clone(),
                &table,
                root.as_deref(),
                0,
            )
            .await
            {
                Ok(val) => {
                    let bytes = val.to_string_lossy().into_owned().into_bytes();
                    write_pipes_async(context.stdout, context.stderr, bytes, Vec::new()).await;
                    ExecuteResult::Continue(0, changes, Vec::new())
                }
                Err(msg) => {
                    async_err_continue(context.stdout, context.stderr, msg, 1, changes).await
                }
            }
        })
    }
}

struct SetVarCommand {
    ctx: ExecCtx,
    table: RewriteTable,
}

impl ShellCommand for SetVarCommand {
    fn execute(&self, context: ShellCommandContext) -> LocalBoxFuture<'static, ExecuteResult> {
        self.ctx.stats.used_builtin.store(true, Ordering::Relaxed);
        let entry = context
            .args
            .first()
            .and_then(|a| a.to_str())
            .and_then(|s| s.parse::<usize>().ok())
            .and_then(|idx| self.table.get(idx));
        let Some(RewriteEntry::SetVar(env_var)) = entry else {
            return async move {
                async_err_continue(
                    context.stdout,
                    context.stderr,
                    "internal setvar entry missing",
                    127,
                    Vec::new(),
                )
                .await
            }
            .boxed_local();
        };
        let table = self.table.clone();
        let root = self.ctx.root.clone();
        Box::pin(async move {
            let mut eval_state = context.state.clone();
            let mut changes = Vec::new();
            let (evaluated, sub_status) = with_sub_status(eval_word_parts_bash(
                env_var.value.into_parts(),
                true,
                true,
                &mut eval_state,
                &mut changes,
                context.stdin,
                context.stderr.clone(),
                &table,
                root.as_deref(),
                0,
            ))
            .await;
            let vals = match evaluated {
                Ok(v) => v,
                Err(msg) => {
                    return async_err_continue(context.stdout, context.stderr, msg, 1, changes)
                        .await;
                }
            };
            let val = vals.into_iter().next().unwrap_or_default();
            changes.push(EnvChange::SetShellVar(canon_var_name(&env_var.name), val));
            ExecuteResult::Continue(sub_status.unwrap_or(0), changes, Vec::new())
        })
    }
}

#[allow(clippy::too_many_arguments)]
async fn apply_redirect_specs_async(
    specs: Vec<MultiRedirSpec>,
    eval_state: &mut ShellState,
    changes: &mut Vec<EnvChange>,
    orig_stdin: &ShellPipeReader,
    orig_stderr: &ShellPipeWriter,
    run_stdin: &mut ShellPipeReader,
    run_stdout: &mut ShellPipeWriter,
    run_stderr: &mut ShellPipeWriter,
    redirect_guard: &mut RedirectCacheGuard,
    ctx: &ExecCtx,
    table: &RewriteTable,
) -> Result<(), String> {
    // Only the LAST stdin redirect wins: earlier heredocs/herestrings are skipped
    // outright (no expansion, no writer thread); earlier `<file`s still open so a
    // missing file fails like bash.
    let last_stdin = specs.iter().rposition(|s| {
        matches!(
            s.op,
            MultiRedirOp::Input | MultiRedirOp::Heredoc { .. } | MultiRedirOp::Herestring { .. }
        )
    });
    let mut here_payload: Option<Vec<u8>> = None;
    for (idx, spec) in specs.into_iter().enumerate() {
        match spec.op {
            MultiRedirOp::Dup { from, to } => {
                if from == 2 && to == 1 {
                    *run_stderr = run_stdout.clone();
                } else if from == 1 && to == 2 {
                    *run_stdout = run_stderr.clone();
                } else if from != to {
                    return Err(
                        "only duplicating between stdout (1) and stderr (2) is supported"
                            .to_string(),
                    );
                }
            }
            MultiRedirOp::Heredoc { body, expand } => {
                if Some(idx) != last_stdin {
                    continue;
                }
                let text = if expand {
                    let mut text = String::with_capacity(body.len());
                    for piece in split_heredoc_body(&body) {
                        match piece {
                            HeredocPiece::Literal(lit) => text.push_str(&lit),
                            HeredocPiece::Expand(snippet) => {
                                let value = eval_param_sub_snippet(
                                    snippet,
                                    eval_state,
                                    changes,
                                    orig_stdin.clone(),
                                    orig_stderr.clone(),
                                    table,
                                    ctx.root.as_deref(),
                                    0,
                                )
                                .await?;
                                text.push_str(&value);
                            }
                        }
                    }
                    text
                } else {
                    body
                };
                here_payload = Some(text.into_bytes());
            }
            MultiRedirOp::Herestring { word } => {
                if Some(idx) != last_stdin {
                    continue;
                }
                let mut text = eval_word_snippet(
                    word,
                    false,
                    eval_state,
                    changes,
                    orig_stdin.clone(),
                    orig_stderr.clone(),
                    table,
                    ctx.root.as_deref(),
                    0,
                )
                .await?;
                text.push('\n');
                here_payload = Some(text.into_bytes());
            }
            MultiRedirOp::Input | MultiRedirOp::Output { .. } => {
                let word = spec
                    .target
                    .ok_or_else(|| "redirect path was empty".to_string())?;
                // bash parity: an unquoted target that splits into several words is an
                // "ambiguous redirect", so spill paths with spaces need `< "$FILE_x"`.
                let targets = eval_word_parts_bash(
                    word.into_parts(),
                    false,
                    false,
                    eval_state,
                    changes,
                    orig_stdin.clone(),
                    orig_stderr.clone(),
                    table,
                    ctx.root.as_deref(),
                    0,
                )
                .await?;
                if targets.len() != 1 {
                    return Err(format!(
                        "redirect path must be 1 argument, but found {}",
                        targets.len()
                    ));
                }
                let raw_path = targets[0].to_string_lossy().into_owned();
                if raw_path.is_empty() {
                    return Err("redirect path was empty".to_string());
                }
                match spec.op {
                    MultiRedirOp::Input => {
                        let reader = open_input_redirect_async(
                            eval_state.cwd().clone(),
                            raw_path,
                            ctx.clone(),
                        )
                        .await?;
                        if Some(idx) == last_stdin {
                            *run_stdin = reader;
                        }
                    }
                    MultiRedirOp::Output { fd, append } => {
                        let target = open_output_redirect_async(
                            eval_state.cwd().clone(),
                            raw_path,
                            append,
                            ctx.root.clone(),
                        )
                        .await?;
                        let pipe_w = match target {
                            OutputRedirect::Writer(w, path_opt) => {
                                if let Some(p) = path_opt {
                                    redirect_guard.0.push(p);
                                }
                                w
                            }
                            OutputRedirect::Stdout => run_stdout.clone(),
                            OutputRedirect::Stderr => run_stderr.clone(),
                        };
                        match fd {
                            1 => *run_stdout = pipe_w,
                            2 => *run_stderr = pipe_w,
                            12 => {
                                *run_stdout = pipe_w.clone();
                                *run_stderr = pipe_w;
                            }
                            _ => {
                                return Err(
                                    "only redirecting to stdout (1) and stderr (2) is supported"
                                        .to_string(),
                                );
                            }
                        }
                    }
                    _ => unreachable!(),
                }
            }
        }
    }
    if let Some(bytes) = here_payload {
        // Replacing `run_stdin` drops its previous reader clone right away.
        *run_stdin = spawn_stdin_feeder(bytes, Arc::clone(&ctx.stats))?;
    }
    Ok(())
}

fn single_redirect_to_spec(redir: parser::Redirect) -> Result<Option<MultiRedirSpec>, String> {
    match redir.io_file {
        IoFile::Word(w) => match redir.op {
            RedirectOp::Input(RedirectOpInput::Redirect) => {
                if redir.maybe_fd.is_some() {
                    return Err(
                        "input redirects with file descriptors are not supported".to_string()
                    );
                }
                Ok(Some(MultiRedirSpec {
                    op: MultiRedirOp::Input,
                    target: Some(w),
                }))
            }
            RedirectOp::Output(op) => {
                let fd = match redir.maybe_fd {
                    Some(RedirectFd::Fd(1)) | None => 1,
                    Some(RedirectFd::Fd(2)) => 2,
                    Some(RedirectFd::StdoutStderr) => 12,
                    Some(RedirectFd::Fd(_)) => {
                        return Err(
                            "only redirecting to stdout (1) and stderr (2) is supported"
                                .to_string(),
                        );
                    }
                };
                Ok(Some(MultiRedirSpec {
                    op: MultiRedirOp::Output {
                        fd,
                        append: op == RedirectOpOutput::Append,
                    },
                    target: Some(w),
                }))
            }
        },
        IoFile::Fd(fd) => {
            if let RedirectOp::Output(_) = redir.op {
                if fd == 1 && redir.maybe_fd == Some(RedirectFd::Fd(2)) {
                    return Ok(Some(MultiRedirSpec {
                        op: MultiRedirOp::Dup { from: 2, to: 1 },
                        target: None,
                    }));
                } else if fd == 2 && matches!(redir.maybe_fd, Some(RedirectFd::Fd(1)) | None) {
                    return Ok(Some(MultiRedirSpec {
                        op: MultiRedirOp::Dup { from: 1, to: 2 },
                        target: None,
                    }));
                }
            }
            Ok(None)
        }
    }
}

async fn dispatch_evaluated_command(
    mut sub_ctx: ShellCommandContext,
    ctx: ExecCtx,
    deadline: Option<Instant>,
    mut changes: Vec<EnvChange>,
    allow_multiredir: bool,
) -> ExecuteResult {
    if sub_ctx.args.is_empty() {
        return ExecuteResult::Continue(0, changes, Vec::new());
    }
    let cmd_os = sub_ctx.args.remove(0);
    let cmd_str = cmd_os.to_string_lossy().into_owned();
    if cmd_str.is_empty() {
        return async_err_continue(
            sub_ctx.stdout,
            sub_ctx.stderr,
            "command name was empty",
            1,
            changes,
        )
        .await;
    }
    if matches!(
        cmd_str.as_str(),
        DYN_EXEC_INTERNAL
            | WORD_EXEC_INTERNAL
            | WORD_SETVAR_INTERNAL
            | PARAM_EXEC_INTERNAL
            | FG_DONE_INTERNAL
    ) || (cmd_str == MULTI_REDIR_INTERNAL && !allow_multiredir)
    {
        return async_err_continue(
            sub_ctx.stdout,
            sub_ctx.stderr,
            format!("{cmd_str}: command not found"),
            127,
            changes,
        )
        .await;
    }
    let resolved_cmd = sub_ctx.state.resolve_custom_command(&cmd_os).or_else(|| {
        let lower = cmd_str.to_ascii_lowercase();
        if is_builtin_name(&lower) {
            sub_ctx.state.resolve_custom_command(OsStr::new(&lower))
        } else {
            None
        }
    });
    let res = if let Some(cmd_impl) = resolved_cmd {
        cmd_impl.execute(sub_ctx).await
    } else {
        ExternalWinCommand {
            command_name: cmd_str,
            ctx,
            deadline,
            resolved_exe: None,
        }
        .execute(sub_ctx)
        .await
    };
    if changes.is_empty() {
        res
    } else {
        match res {
            ExecuteResult::Exit(code, handles) => ExecuteResult::Exit(code, handles),
            ExecuteResult::Continue(code, sub_changes, handles) => {
                changes.extend(sub_changes);
                ExecuteResult::Continue(code, changes, handles)
            }
        }
    }
}

struct WordExecCommand {
    ctx: ExecCtx,
    deadline: Option<Instant>,
    table: RewriteTable,
}

impl ShellCommand for WordExecCommand {
    fn execute(&self, context: ShellCommandContext) -> LocalBoxFuture<'static, ExecuteResult> {
        let entry = context
            .args
            .first()
            .and_then(|a| a.to_str())
            .and_then(|s| s.parse::<usize>().ok())
            .and_then(|idx| self.table.get(idx));
        let Some(RewriteEntry::ExecCmd { command, redirect }) = entry else {
            return async move {
                async_err_continue(
                    context.stdout,
                    context.stderr,
                    "internal word_exec entry missing",
                    127,
                    Vec::new(),
                )
                .await
            }
            .boxed_local();
        };
        let allow_multiredir = command
            .args
            .first()
            .and_then(literal_word_text)
            .as_deref()
            == Some(MULTI_REDIR_INTERNAL);
        let ctx = self.ctx.clone();
        let deadline = self.deadline;
        let table = self.table.clone();
        Box::pin(async move {
            let mut eval_state = context.state.clone();
            let mut changes = Vec::new();
            let mut evaluated_args = Vec::new();
            for w in command.args {
                match eval_word_parts_bash(
                    w.into_parts(),
                    false,
                    false,
                    &mut eval_state,
                    &mut changes,
                    context.stdin.clone(),
                    context.stderr.clone(),
                    &table,
                    ctx.root.as_deref(),
                    0,
                )
                .await
                {
                    Ok(items) => evaluated_args.extend(items),
                    Err(msg) => {
                        return async_err_continue(context.stdout, context.stderr, msg, 1, changes)
                            .await;
                    }
                }
            }

            let mut redirect_guard = RedirectCacheGuard(Vec::new());
            let mut run_stdin = context.stdin.clone();
            let mut run_stdout = context.stdout.clone();
            let mut run_stderr = context.stderr.clone();

            if let Some(redir) = redirect {
                let spec_opt = match single_redirect_to_spec(redir) {
                    Ok(s) => s,
                    Err(msg) => {
                        return async_err_continue(context.stdout, context.stderr, msg, 1, changes)
                            .await;
                    }
                };
                if let Some(spec) = spec_opt {
                    if let Err(msg) = apply_redirect_specs_async(
                        vec![spec],
                        &mut eval_state,
                        &mut changes,
                        &context.stdin,
                        &context.stderr,
                        &mut run_stdin,
                        &mut run_stdout,
                        &mut run_stderr,
                        &mut redirect_guard,
                        &ctx,
                        &table,
                    )
                    .await
                    {
                        return async_err_continue(context.stdout, context.stderr, msg, 1, changes)
                            .await;
                    }
                }
            }

            let mut cmd_state = eval_state.clone();
            for ev in command.env_vars {
                match eval_word_parts_bash(
                    ev.value.into_parts(),
                    true,
                    true,
                    &mut eval_state,
                    &mut changes,
                    context.stdin.clone(),
                    context.stderr.clone(),
                    &table,
                    ctx.root.as_deref(),
                    0,
                )
                .await
                {
                    Ok(vals) => {
                        let v = vals.into_iter().next().unwrap_or_default();
                        cmd_state.apply_env_var(OsStr::new(&ev.name), OsStr::new(&v));
                    }
                    Err(msg) => {
                        return async_err_continue(context.stdout, context.stderr, msg, 1, changes)
                            .await;
                    }
                }
            }

            dispatch_evaluated_command(
                ShellCommandContext {
                    args: evaluated_args,
                    state: cmd_state,
                    stdin: run_stdin,
                    stdout: run_stdout,
                    stderr: run_stderr,
                    execute_command_args: context.execute_command_args,
                },
                ctx,
                deadline,
                changes,
                allow_multiredir,
            )
            .await
        })
    }
}

struct MultiRedirExecCommand {
    ctx: ExecCtx,
    deadline: Option<Instant>,
    table: RewriteTable,
}

impl ShellCommand for MultiRedirExecCommand {
    fn execute(&self, mut context: ShellCommandContext) -> LocalBoxFuture<'static, ExecuteResult> {
        let entry = context
            .args
            .first()
            .and_then(|a| a.to_str())
            .and_then(|s| s.parse::<usize>().ok())
            .and_then(|idx| self.table.get(idx));
        let Some(RewriteEntry::MultiRedir(specs)) = entry else {
            return async move {
                async_err_continue(
                    context.stdout,
                    context.stderr,
                    "internal multiredir entry missing",
                    127,
                    Vec::new(),
                )
                .await
            }
            .boxed_local();
        };
        context.args.remove(0);
        let ctx = self.ctx.clone();
        let deadline = self.deadline;
        let table = self.table.clone();
        Box::pin(async move {
            let mut eval_state = context.state.clone();
            let mut changes = Vec::new();
            let mut redirect_guard = RedirectCacheGuard(Vec::new());
            let mut run_stdin = context.stdin.clone();
            let mut run_stdout = context.stdout.clone();
            let mut run_stderr = context.stderr.clone();

            if let Err(msg) = apply_redirect_specs_async(
                specs,
                &mut eval_state,
                &mut changes,
                &context.stdin,
                &context.stderr,
                &mut run_stdin,
                &mut run_stdout,
                &mut run_stderr,
                &mut redirect_guard,
                &ctx,
                &table,
            )
            .await
            {
                return async_err_continue(context.stdout, context.stderr, msg, 1, changes).await;
            }

            dispatch_evaluated_command(
                ShellCommandContext {
                    args: context.args,
                    state: eval_state,
                    stdin: run_stdin,
                    stdout: run_stdout,
                    stderr: run_stderr,
                    execute_command_args: context.execute_command_args,
                },
                ctx,
                deadline,
                changes,
                false,
            )
            .await
        })
    }
}

fn build_custom_commands(
    ctx: &ExecCtx,
    info: &AstWalkInfo,
    deadline: Option<Instant>,
    table: &RewriteTable,
) -> HashMap<String, Rc<dyn ShellCommand>> {
    let cap = if info.has_dynamic_command {
        BUILTIN_REGISTRY.len() + info.externals.len() + info.builtin_aliases.len() + 5
    } else {
        info.used_builtins.len() + info.externals.len() + info.builtin_aliases.len() + 5
    };
    let mut map: HashMap<String, Rc<dyn ShellCommand>> = HashMap::with_capacity(cap);
    for spec in BUILTIN_REGISTRY {
        if !info.has_dynamic_command && !info.used_builtins.contains(spec.name) {
            continue;
        }
        if let Some(factory) = spec.deno_factory {
            if let Some(cmd) = factory(ctx, info, deadline) {
                let wrapped: Rc<dyn ShellCommand> = if spec.control_flow {
                    cmd
                } else {
                    Rc::new(OptOutBuiltinCommand {
                        spec,
                        builtin: cmd,
                        ctx: ctx.clone(),
                        deadline,
                    })
                };
                map.insert(spec.name.to_string(), wrapped);
            }
        }
    }
    map.insert(
        DYN_EXEC_INTERNAL.to_string(),
        Rc::new(DynExecCommand {
            ctx: ctx.clone(),
            deadline,
        }),
    );
    map.insert(
        ARITH_EXEC_INTERNAL.to_string(),
        Rc::new(ArithCommand { ctx: ctx.clone() }),
    );
    map.insert(
        PARAM_EXEC_INTERNAL.to_string(),
        Rc::new(ParamCommand {
            ctx: ctx.clone(),
            table: table.clone(),
        }),
    );
    if !table.is_empty() {
        map.insert(
            WORD_SETVAR_INTERNAL.to_string(),
            Rc::new(SetVarCommand {
                ctx: ctx.clone(),
                table: table.clone(),
            }),
        );
        map.insert(
            WORD_EXEC_INTERNAL.to_string(),
            Rc::new(WordExecCommand {
                ctx: ctx.clone(),
                deadline,
                table: table.clone(),
            }),
        );
        map.insert(
            MULTI_REDIR_INTERNAL.to_string(),
            Rc::new(MultiRedirExecCommand {
                ctx: ctx.clone(),
                deadline,
                table: table.clone(),
            }),
        );
    }
    for alias in &info.builtin_aliases {
        let lower = alias.to_ascii_lowercase();
        if let Some(target) = map.get(&lower).cloned() {
            map.insert(alias.clone(), target);
        }
    }
    #[cfg(test)]
    map.insert(
        TEST_BLOCK_LOCALSET_INTERNAL.to_string(),
        Rc::new(TestBlockLocalsetCommand),
    );
    for ext_name in &info.externals {
        if !map.contains_key(ext_name) {
            map.insert(
                ext_name.clone(),
                Rc::new(ExternalWinCommand {
                    command_name: ext_name.clone(),
                    ctx: ctx.clone(),
                    deadline,
                    resolved_exe: None,
                }),
            );
        }
    }
    map
}

#[cfg(test)]
const TEST_BLOCK_LOCALSET_INTERNAL: &str = "__fastsh_block_localset";

#[cfg(test)]
pub(super) type TestBlockGate = Arc<(std::sync::Mutex<bool>, std::sync::Condvar)>;

#[cfg(test)]
static TEST_BLOCK_GATE: parking_lot::Mutex<Option<TestBlockGate>> =
    parking_lot::const_mutex(None);

#[cfg(test)]
pub(super) fn install_test_localset_block_gate() -> TestBlockGate {
    let gate = Arc::new((std::sync::Mutex::new(false), std::sync::Condvar::new()));
    *TEST_BLOCK_GATE.lock() = Some(gate.clone());
    gate
}

#[cfg(test)]
pub(super) fn release_test_localset_block_gate(gate: &TestBlockGate) {
    let (lock, cvar) = &**gate;
    if let Ok(mut released) = lock.lock() {
        *released = true;
        cvar.notify_all();
    }
    let mut active = TEST_BLOCK_GATE.lock();
    if active.as_ref().is_some_and(|g| Arc::ptr_eq(g, gate)) {
        *active = None;
    }
}

#[cfg(test)]
struct TestBlockLocalsetCommand;

#[cfg(test)]
impl ShellCommand for TestBlockLocalsetCommand {
    fn execute(&self, _context: ShellCommandContext) -> LocalBoxFuture<'static, ExecuteResult> {
        let gate = TEST_BLOCK_GATE.lock().clone();
        if let Some(gate) = gate {
            let (lock, cvar) = &*gate;
            if let Ok(mut released) = lock.lock() {
                let cap = Instant::now() + Duration::from_secs(10);
                while !*released {
                    let Some(rem) = cap.checked_duration_since(Instant::now()) else {
                        break;
                    };
                    let (guard, timeout_res) = cvar.wait_timeout(released, rem).unwrap();
                    released = guard;
                    if timeout_res.timed_out() {
                        break;
                    }
                }
            }
        }
        Box::pin(futures::future::ready(ExecuteResult::from_exit_code(0)))
    }
}

const BG_ASYNC_GRACE_MS: u64 = 150;
const BG_ABORT_GRACE_MS: u64 = 20;
const WATCHDOG_GRACE_MS: u64 = 1000;
const WATCHDOG_STDERR_MARKER: &str =
    "[fastsh: watchdog fired — internal deadlock, worker thread leaked]\n";
const WATCHDOG_HINT: &str =
    "command stalled an internal worker thread; please report an issue with the command";

struct PwdCommand {
    ctx: ExecCtx,
}

impl ShellCommand for PwdCommand {
    fn execute(&self, context: ShellCommandContext) -> LocalBoxFuture<'static, ExecuteResult> {
        self.ctx.stats.used_builtin.store(true, Ordering::Relaxed);
        let args = arg_strings(&context.args);
        let mut logical = false;
        let mut err_msg: Option<String> = None;
        for arg in &args {
            if arg == "--" {
                break;
            }
            if arg.starts_with("--") {
                err_msg = Some(format!("pwd: unsupported flag: {arg}\n"));
                break;
            }
            if arg.starts_with('-') && arg.len() > 1 {
                for ch in arg[1..].chars() {
                    match ch {
                        'L' => logical = true,
                        'P' => logical = false,
                        other => {
                            err_msg = Some(format!("pwd: unsupported flag: -{other}\n"));
                            break;
                        }
                    }
                }
                if err_msg.is_some() {
                    break;
                }
            }
        }
        let stdout = context.stdout;
        let stderr = context.stderr;
        if let Some(err) = err_msg {
            return async move {
                write_pipes_async(stdout, stderr, Vec::new(), err.into_bytes()).await;
                ExecuteResult::from_exit_code(1)
            }
            .boxed_local();
        }
        let cwd = context.state.cwd().clone();
        if !logical {
            let out = format!("{}\n", cwd.display()).into_bytes();
            return async move {
                write_pipes_async(stdout, stderr, out, Vec::new()).await;
                ExecuteResult::from_exit_code(0)
            }
            .boxed_local();
        }
        async move {
            let code = tokio::task::spawn_blocking(move || {
                let resolved = canonicalize_clean(&cwd).unwrap_or(cwd);
                let mut stdout = stdout;
                let _ = stdout.write_line(&resolved.to_string_lossy());
                0
            })
            .await
            .unwrap_or(1);
            ExecuteResult::from_exit_code(code)
        }
        .boxed_local()
    }
}

const FG_DONE_INTERNAL: &str = "__fastsh_fg_done";
const FG_EXIT_INTERNAL: &str = "__fastsh_fg_exit";
const BG_SESSION_HINT: &str = "use session(action=\"start\") for persistent servers";

struct FgAsyncTracker {
    done_notify: tokio::sync::Notify,
    done_recorded: AtomicBool,
    exit_code: AtomicI32,
}

impl FgAsyncTracker {
    fn new() -> Self {
        Self {
            done_notify: tokio::sync::Notify::new(),
            done_recorded: AtomicBool::new(false),
            exit_code: AtomicI32::new(0),
        }
    }

    fn record(&self, code: i32) {
        self.exit_code.store(code, Ordering::SeqCst);
        self.done_recorded.store(true, Ordering::SeqCst);
        self.done_notify.notify_one();
    }
}

struct FgDoneCommand {
    tracker: Arc<FgAsyncTracker>,
}

impl ShellCommand for FgDoneCommand {
    fn execute(&self, context: ShellCommandContext) -> LocalBoxFuture<'static, ExecuteResult> {
        let prev = context
            .state
            .get_var(OsStr::new("?"))
            .and_then(|v| v.to_str())
            .and_then(|s| s.parse::<i32>().ok())
            .unwrap_or(0);
        self.tracker.record(prev);
        Box::pin(futures::future::ready(ExecuteResult::Continue(
            prev,
            Vec::new(),
            Vec::new(),
        )))
    }
}

struct FgExitCommand {
    tracker: Arc<FgAsyncTracker>,
}

impl ShellCommand for FgExitCommand {
    fn execute(&self, context: ShellCommandContext) -> LocalBoxFuture<'static, ExecuteResult> {
        let (res, err_line) = match context.args.len() {
            0 => {
                let code = context
                    .state
                    .get_var(OsStr::new("?"))
                    .and_then(|v| v.to_str())
                    .and_then(|s| s.parse::<i32>().ok())
                    .unwrap_or(0);
                (ExecuteResult::Exit(code, Vec::new()), None)
            }
            1 => {
                let raw = context.args[0].to_string_lossy();
                match raw.parse::<i32>() {
                    Ok(n) => (ExecuteResult::Exit(n.rem_euclid(256), Vec::new()), None),
                    Err(_) => (
                        ExecuteResult::Exit(2, Vec::new()),
                        Some("exit: numeric argument required.\n"),
                    ),
                }
            }
            _ => (
                ExecuteResult::Exit(2, Vec::new()),
                Some("exit: too many arguments\n"),
            ),
        };
        if let ExecuteResult::Exit(code, _) = &res {
            self.tracker.record(*code);
        }
        if let Some(msg) = err_line {
            let stdout = context.stdout;
            let stderr = context.stderr;
            return async move {
                write_pipes_async(stdout, stderr, Vec::new(), msg.as_bytes().to_vec()).await;
                res
            }
            .boxed_local();
        }
        Box::pin(futures::future::ready(res))
    }
}

fn sequential_list_has_async(list: &SequentialList) -> bool {
    list.items
        .iter()
        .any(|item| item.is_async || sequence_has_async(&item.sequence))
}

fn sequence_has_async(seq: &parser::Sequence) -> bool {
    match seq {
        parser::Sequence::ShellVar(_) => false,
        parser::Sequence::Pipeline(p) => pipeline_has_async(&p.inner),
        parser::Sequence::BooleanList(b) => {
            sequence_has_async(&b.current) || sequence_has_async(&b.next)
        }
    }
}

fn pipeline_has_async(inner: &parser::PipelineInner) -> bool {
    match inner {
        parser::PipelineInner::Command(c) => match &c.inner {
            parser::CommandInner::Simple(_) => false,
            parser::CommandInner::Subshell(sub) => sequential_list_has_async(sub),
        },
        parser::PipelineInner::PipeSequence(ps) => {
            let cur = match &ps.current.inner {
                parser::CommandInner::Simple(_) => false,
                parser::CommandInner::Subshell(sub) => sequential_list_has_async(sub),
            };
            cur || pipeline_has_async(&ps.next)
        }
    }
}

fn rewrite_top_level_exit(list: &mut SequentialList) {
    for item in &mut list.items {
        if !item.is_async {
            rewrite_top_level_exit_seq(&mut item.sequence);
        }
    }
}

fn rewrite_top_level_exit_seq(seq: &mut parser::Sequence) {
    match seq {
        parser::Sequence::ShellVar(_) => {}
        parser::Sequence::BooleanList(b) => {
            rewrite_top_level_exit_seq(&mut b.current);
            rewrite_top_level_exit_seq(&mut b.next);
        }
        parser::Sequence::Pipeline(p) => {
            if let parser::PipelineInner::Command(c) = &mut p.inner {
                if let parser::CommandInner::Simple(simple) = &mut c.inner {
                    match simple.args.first().and_then(literal_word_text).as_deref() {
                        Some("exit") => {
                            simple.args[0] = parser::Word::new_word(FG_EXIT_INTERNAL);
                        }
                        Some(MULTI_REDIR_INTERNAL)
                            if simple.args.get(2).and_then(literal_word_text).as_deref()
                                == Some("exit") =>
                        {
                            simple.args[2] = parser::Word::new_word(FG_EXIT_INTERNAL);
                        }
                        _ => {}
                    }
                }
            }
        }
    }
}

fn append_fg_done_sentinel(list: &mut SequentialList) {
    let cmd = parser::Command::from(parser::SimpleCommand {
        env_vars: Vec::new(),
        args: vec![parser::Word::new_word(FG_DONE_INTERNAL)],
    });
    list.items.push(parser::SequentialListItem {
        is_async: false,
        ends_line: true,
        sequence: cmd.into(),
    });
}

// ============================================================================
// Shell Control & Guarded Built-ins (`export`, `test`, `[`, `unset`, `fetch`, `websearch`)
// ============================================================================

struct EchoCommand {
    ctx: ExecCtx,
}

impl ShellCommand for EchoCommand {
    fn execute(&self, context: ShellCommandContext) -> LocalBoxFuture<'static, ExecuteResult> {
        self.ctx.stats.used_builtin.store(true, Ordering::Relaxed);
        let args = arg_strings(&context.args);
        let out = format_echo_output_bytes(&args);
        let stdout = context.stdout;
        let stderr = context.stderr;
        async move {
            write_pipes_async(stdout, stderr, out, Vec::new()).await;
            ExecuteResult::from_exit_code(0)
        }
        .boxed_local()
    }
}

struct GuardedExportCommand {
    stats: Arc<ExecStats>,
}

impl ShellCommand for GuardedExportCommand {
    fn execute(&self, context: ShellCommandContext) -> LocalBoxFuture<'static, ExecuteResult> {
        self.stats.used_builtin.store(true, Ordering::Relaxed);
        let mut changes = Vec::new();
        for arg in &context.args {
            if let Some(s) = arg.to_str() {
                if let Some((name, val)) = s.split_once('=') {
                    if name.eq_ignore_ascii_case("PWD") {
                        return async move {
                            async_err_continue(
                                context.stdout,
                                context.stderr,
                                "[blocked by --root: cannot export PWD under --root]",
                                1,
                                Vec::new(),
                            )
                            .await
                        }
                        .boxed_local();
                    }
                    changes.push(EnvChange::SetEnvVar(name.into(), val.into()));
                }
            }
        }
        Box::pin(futures::future::ready(ExecuteResult::Continue(
            0,
            changes,
            Vec::new(),
        )))
    }
}

fn eval_test_unary(op: &str, arg: &str, cwd: &Path, ctx: &ExecCtx) -> Result<bool, String> {
    match op {
        "-n" => Ok(!arg.is_empty()),
        "-z" => Ok(arg.is_empty()),
        "-L" | "-h" => {
            // Use `Unlink` so `--root` checks the link's parent without dereferencing the final link.
            let resolved = ctx.resolve_path(cwd, arg, PathAccess::Unlink)?;
            let meta = std::fs::symlink_metadata(&resolved).ok();
            Ok(meta.is_some_and(|m| is_reparse_or_symlink(&m)))
        }
        "-e" | "-f" | "-d" | "-s" | "-r" | "-w" | "-x" => {
            let resolved = ctx.resolve_path(cwd, arg, PathAccess::Read)?;
            let meta = std::fs::metadata(&resolved).ok();
            Ok(match op {
                "-e" => meta.is_some(),
                "-f" => meta.is_some_and(|m| m.is_file()),
                "-d" => meta.is_some_and(|m| m.is_dir()),
                "-s" => meta.is_some_and(|m| m.len() > 0),
                "-r" => meta.is_some(),
                "-w" => meta.is_some_and(|m| m.is_dir() || !m.permissions().readonly()),
                "-x" => meta.is_some_and(|m| {
                    if m.is_dir() {
                        return true;
                    }
                    resolved
                        .extension()
                        .and_then(|e| e.to_str())
                        .is_some_and(|e| {
                            matches!(
                                e.to_ascii_lowercase().as_str(),
                                "exe" | "cmd" | "bat" | "com" | "ps1" | "sh"
                            )
                        })
                }),
                _ => unreachable!(),
            })
        }
        _ => Err(format!("unary operator expected: {op}")),
    }
}

fn eval_test_binary(lhs: &str, op: &str, rhs: &str) -> Result<bool, String> {
    match op {
        "=" | "==" => Ok(lhs == rhs),
        "!=" => Ok(lhs != rhs),
        "-eq" | "-ne" | "-lt" | "-le" | "-gt" | "-ge" => {
            let l: i64 = lhs
                .parse()
                .map_err(|_| format!("integer expression expected: {lhs}"))?;
            let r: i64 = rhs
                .parse()
                .map_err(|_| format!("integer expression expected: {rhs}"))?;
            Ok(match op {
                "-eq" => l == r,
                "-ne" => l != r,
                "-lt" => l < r,
                "-le" => l <= r,
                "-gt" => l > r,
                "-ge" => l >= r,
                _ => unreachable!(),
            })
        }
        _ => Err(format!("binary operator expected: {op}")),
    }
}

fn run_test_sync(
    args: &[String],
    cwd: &Path,
    ctx: &ExecCtx,
    is_bracket: bool,
) -> (i32, String, String) {
    let cmd_name = if is_bracket { "[" } else { "test" };
    let slice: &[String] = if is_bracket {
        if args.last().map(String::as_str) != Some("]") {
            return (2, String::new(), "[: missing ']'\n".to_string());
        }
        &args[..args.len() - 1]
    } else {
        args
    };
    let res = match slice.len() {
        0 => Ok(false),
        1 => Ok(!slice[0].is_empty()),
        2 => {
            if slice[0] == "!" {
                Ok(slice[1].is_empty())
            } else {
                eval_test_unary(&slice[0], &slice[1], cwd, ctx)
            }
        }
        // POSIX 3-arg rule: a binary primary in the middle wins over a
        // leading `!`, so `test "!" = "!"` compares strings (true).
        3 if matches!(
            slice[1].as_str(),
            "=" | "==" | "!=" | "-eq" | "-ne" | "-lt" | "-le" | "-gt" | "-ge"
        ) =>
        {
            eval_test_binary(&slice[0], &slice[1], &slice[2])
        }
        3 => {
            if slice[0] == "!" {
                eval_test_unary(&slice[1], &slice[2], cwd, ctx).map(|b| !b)
            } else {
                eval_test_binary(&slice[0], &slice[1], &slice[2])
            }
        }
        4 if slice[0] == "!" => eval_test_binary(&slice[1], &slice[2], &slice[3]).map(|b| !b),
        _ => Err("too many arguments".to_string()),
    };
    match res {
        Ok(true) => (0, String::new(), String::new()),
        Ok(false) => (1, String::new(), String::new()),
        Err(msg) => {
            if msg.starts_with("[blocked by --root") {
                (1, String::new(), format!("{msg}\n"))
            } else {
                (2, String::new(), format!("{cmd_name}: {msg}\n"))
            }
        }
    }
}

fn exec_blocking_test(
    context: ShellCommandContext,
    ctx: &ExecCtx,
    is_bracket: bool,
) -> LocalBoxFuture<'static, ExecuteResult> {
    ctx.stats.used_builtin.store(true, Ordering::Relaxed);
    let ctx = ctx.clone();
    let args = arg_strings(&context.args);
    let cwd = context.state.cwd().clone();
    let mut stderr = context.stderr;
    async move {
        let code = tokio::task::spawn_blocking(move || {
            let (code, _, err) = run_test_sync(&args, &cwd, &ctx, is_bracket);
            if !err.is_empty() {
                let _ = stderr.write_all(err.as_bytes());
            }
            code
        })
        .await
        .unwrap_or(1);
        ExecuteResult::from_exit_code(code)
    }
    .boxed_local()
}

struct GuardedTestCommand {
    ctx: ExecCtx,
}

impl ShellCommand for GuardedTestCommand {
    fn execute(&self, context: ShellCommandContext) -> LocalBoxFuture<'static, ExecuteResult> {
        exec_blocking_test(context, &self.ctx, false)
    }
}

struct BracketTestCommand {
    ctx: ExecCtx,
}

impl ShellCommand for BracketTestCommand {
    fn execute(&self, context: ShellCommandContext) -> LocalBoxFuture<'static, ExecuteResult> {
        exec_blocking_test(context, &self.ctx, true)
    }
}

struct DynExecCommand {
    ctx: ExecCtx,
    deadline: Option<Instant>,
}

impl ShellCommand for DynExecCommand {
    fn execute(&self, mut context: ShellCommandContext) -> LocalBoxFuture<'static, ExecuteResult> {
        if context.args.is_empty() {
            return Box::pin(futures::future::ready(ExecuteResult::from_exit_code(0)));
        }
        let cmd_os = context.args.remove(0);
        let cmd_str = cmd_os.to_string_lossy().into_owned();
        if cmd_str.is_empty() {
            return async move {
                async_err_continue(
                    context.stdout,
                    context.stderr,
                    "command name was empty",
                    1,
                    Vec::new(),
                )
                .await
            }
            .boxed_local();
        }
        if matches!(
            cmd_str.as_str(),
            DYN_EXEC_INTERNAL
                | WORD_EXEC_INTERNAL
                | WORD_SETVAR_INTERNAL
                | PARAM_EXEC_INTERNAL
                | MULTI_REDIR_INTERNAL
                | FG_DONE_INTERNAL
                | FG_EXIT_INTERNAL
        ) {
            return async move {
                async_err_continue(
                    context.stdout,
                    context.stderr,
                    format!("{cmd_str}: command not found"),
                    127,
                    Vec::new(),
                )
                .await
            }
            .boxed_local();
        }
        if let Some(cmd) = context.state.resolve_custom_command(&cmd_os) {
            return cmd.execute(context);
        }
        let lower = cmd_str.to_ascii_lowercase();
        if is_builtin_name(&lower) {
            if let Some(cmd) = context.state.resolve_custom_command(OsStr::new(&lower)) {
                return cmd.execute(context);
            }
        }
        ExternalWinCommand {
            command_name: cmd_str,
            ctx: self.ctx.clone(),
            deadline: self.deadline,
            resolved_exe: None,
        }
        .execute(context)
    }
}

const UNSET_FLAGS: &[FlagSpec] = &[FlagSpec::flag("var", Some('v'), None)];

struct WindowsUnsetCommand {
    stats: Arc<ExecStats>,
}

impl ShellCommand for WindowsUnsetCommand {
    fn execute(&self, context: ShellCommandContext) -> LocalBoxFuture<'static, ExecuteResult> {
        self.stats.used_builtin.store(true, Ordering::Relaxed);
        let args = arg_strings(&context.args);
        let parsed = match PosixArgParser::parse("unset", UNSET_FLAGS, &args, ParseOptions::default())
        {
            Ok(p) => p,
            Err(msg) => {
                return async move {
                    async_err_continue(context.stdout, context.stderr, msg, 1, Vec::new()).await
                }
                .boxed_local();
            }
        };
        let mut changes = Vec::new();
        for name in parsed.into_positionals() {
            let upper = name.to_ascii_uppercase();
            changes.push(EnvChange::UnsetVar(OsString::from(&upper)));
            if upper != name {
                changes.push(EnvChange::UnsetVar(OsString::from(&name)));
            }
        }
        Box::pin(futures::future::ready(ExecuteResult::Continue(
            0,
            changes,
            Vec::new(),
        )))
    }
}

pub(crate) async fn write_pipes_async(
    mut stdout: ShellPipeWriter,
    mut stderr: ShellPipeWriter,
    out: Vec<u8>,
    err: Vec<u8>,
) {
    if out.is_empty() && err.is_empty() {
        return;
    }
    let _ = tokio::task::spawn_blocking(move || {
        if !out.is_empty() {
            let _ = stdout.write_all(&out);
        }
        if !err.is_empty() {
            let _ = stderr.write_all(&err);
        }
    })
    .await;
}

const FETCH_USAGE: &str = "\
Usage: fetch <url> [OPTIONS]
Options:
  --raw              Print raw response without HTML-to-markdown or smart digest
  --fresh            Bypass 1-hour cache
  --links            Preserve markdown links in output
  --max-chars N      Maximum output characters (0 = full markdown without smart digest)
  -n, --lines A-B    Extract line range (or N for 1..=N)
  --find REGEX       Filter lines matching regex
  --section HEADING  Extract matching section
  -q, --query TEXT   Search/rank sections by query
  --timeout MS       Request timeout in milliseconds
  -o, --output FILE  Save response body to file
  -h, --help         Show this help message\n";

const FETCH_FLAGS: &[FlagSpec] = &[
    FlagSpec::flag("help", Some('h'), Some("help")),
    FlagSpec::flag("raw", None, Some("raw")),
    FlagSpec::flag("fresh", None, Some("fresh")),
    FlagSpec::flag("links", None, Some("links")),
    FlagSpec::usize_range("max_chars", None, Some("max-chars"), 0, usize::MAX),
    FlagSpec::str("lines", Some('n'), Some("lines")),
    FlagSpec::str("find", None, Some("find")),
    FlagSpec::str("section", None, Some("section")),
    FlagSpec::str("query", None, Some("query")).with_aliases(&["q"]),
    FlagSpec::u64_range("timeout", None, Some("timeout"), 0, u64::MAX),
    FlagSpec::str("output", Some('o'), Some("output")),
];

struct FetchCommand {
    ctx: ExecCtx,
    fetch_pipes: Arc<Vec<FetchPipeSpec>>,
    has_unpiped_fetch: bool,
    is_single_fetch: bool,
}

impl ShellCommand for FetchCommand {
    fn execute(&self, context: ShellCommandContext) -> LocalBoxFuture<'static, ExecuteResult> {
        self.ctx.stats.used_builtin.store(true, Ordering::Relaxed);
        let ctx = self.ctx.clone();
        let fetch_pipes = self.fetch_pipes.clone();
        let has_unpiped_fetch = self.has_unpiped_fetch;
        let is_single_fetch = self.is_single_fetch;
        async move {
            let args = arg_strings(&context.args);
            let cwd = context.state.cwd().clone();
            let stdout = context.stdout;
            let stderr = context.stderr;

            let (is_piped, pipe_lines) = if let Some((_, piped, lines)) =
                fetch_pipes.iter().find(|(ak, _, _)| *ak == args)
            {
                (*piped, *lines)
            } else if !has_unpiped_fetch && fetch_pipes.len() == 1 {
                (fetch_pipes[0].1, fetch_pipes[0].2)
            } else {
                (false, None)
            };

            let opts = match parse_fetch_args(&args, &cwd, pipe_lines.map(|n| (1, n)), &ctx) {
                Ok(Some(o)) => o,
                Ok(None) => {
                    write_pipes_async(stdout, stderr, FETCH_USAGE.as_bytes().to_vec(), Vec::new()).await;
                    return ExecuteResult::from_exit_code(0);
                }
                Err(msg) => {
                    let code = if msg.starts_with("[blocked by --root") { 1 } else { 2 };
                    return async_err_continue(stdout, stderr, msg, code, Vec::new()).await;
                }
            };

            let out_saved = opts.out_file.clone();
            let env = context.state.env_vars().clone();
            let res = web::fetch_url_with_root_env(opts, ctx.root.as_deref(), Some(&env)).await;
            if let Some(p) = out_saved {
                if res.exit_code == 0 {
                    workspace_cache::global().invalidate_file_mutation(&p, true);
                }
            }
            {
                let mut meta = ctx.stats.meta.lock();
                meta.web_tag = Some(res.web_tag);
                if is_single_fetch && !is_piped {
                    meta.source_ref = res.source_ref;
                }
            }
            ctx.stats.web_hits.fetch_add(1, Ordering::Relaxed);
            ctx.stats
                .web_raw_bytes
                .fetch_add(res.original_bytes, Ordering::Relaxed);
            if res.from_cache {
                ctx.stats.web_cached_hits.fetch_add(1, Ordering::Relaxed);
            }
            write_pipes_async(stdout, stderr, res.stdout.into_bytes(), res.stderr.into_bytes()).await;
            ExecuteResult::from_exit_code(res.exit_code)
        }
        .boxed_local()
    }
}

fn parse_fetch_line_range(v: &str) -> Result<(usize, usize), String> {
    if let Some((a, b)) = v.split_once('-') {
        let start: usize = a
            .trim()
            .parse()
            .map_err(|_| format!("fetch: invalid --lines '{v}' (expected N or START-END)"))?;
        let end: usize = b
            .trim()
            .parse()
            .map_err(|_| format!("fetch: invalid --lines '{v}' (expected N or START-END)"))?;
        if start == 0 || end < start {
            return Err(format!(
                "fetch: invalid --lines '{v}' (expected 1 <= START <= END)"
            ));
        }
        Ok((start, end))
    } else {
        let n: usize = v
            .trim()
            .parse()
            .map_err(|_| format!("fetch: invalid --lines '{v}' (expected N or START-END)"))?;
        if n == 0 {
            return Err(format!("fetch: invalid --lines '{v}' (must be >= 1)"));
        }
        Ok((1, n))
    }
}

fn resolve_fetch_out_path(cwd: &Path, raw: &str, ctx: &ExecCtx) -> Result<PathBuf, String> {
    if raw.trim().is_empty() {
        return Err("fetch: -o requires a non-empty file path".to_string());
    }
    let resolved = ctx.resolve_path(cwd, raw, PathAccess::Write)?;
    if crate::atomic_fs::is_raw_dir_target(raw) {
        return Err(format!("fetch: output target '{raw}' is a directory"));
    }
    Ok(resolved)
}

fn parse_fetch_args(
    args: &[String],
    cwd: &Path,
    default_lines: Option<(usize, usize)>,
    ctx: &ExecCtx,
) -> Result<Option<web::FetchOptions>, String> {
    let parsed = PosixArgParser::parse("fetch", FETCH_FLAGS, args, ParseOptions::default())?;
    if parsed.has("help") {
        return Ok(None);
    }
    let lines = match parsed.last_str("lines") {
        Some(v) => Some(parse_fetch_line_range(v)?),
        None => default_lines,
    };
    let out_file = match parsed.last_str("output") {
        Some(v) => Some(resolve_fetch_out_path(cwd, v, ctx)?),
        None => None,
    };
    let mut pos = parsed.positionals().iter();
    let url = pos
        .next()
        .cloned()
        .ok_or_else(|| "fetch: missing URL (usage: fetch <url> [--raw] [--fresh] [--links] [--lines A-B] [--find RE] [--section HD] [--query Q] [-o FILE])".to_string())?;
    if let Some(extra) = pos.next() {
        return Err(format!("fetch: unexpected extra argument '{extra}'"));
    }

    Ok(Some(web::FetchOptions {
        url,
        raw: parsed.has("raw"),
        fresh: parsed.has("fresh"),
        keep_links: parsed.has("links"),
        max_chars: parsed.last_usize("max_chars"),
        lines,
        find: parsed.last_str("find").map(str::to_string),
        section: parsed.last_str("section").map(str::to_string),
        query: parsed.last_str("query").map(str::to_string),
        timeout_ms: parsed.last_u64("timeout"),
        out_file,
    }))
}

const WEBSEARCH_USAGE: &str = "\
Usage: websearch <query>... [OPTIONS]
Options:
  -n, --limit N      Maximum search results (default 8)
  --fetch N          Fetch and digest top N result pages
  --max-chars N      Maximum output characters per page
  --fresh            Bypass search/page cache
  --timeout MS       Request timeout in milliseconds
  -h, --help         Show this help message\n";

const WEBSEARCH_FLAGS: &[FlagSpec] = &[
    FlagSpec::flag("help", Some('h'), Some("help")),
    FlagSpec::flag("fresh", None, Some("fresh")),
    FlagSpec::usize_range("limit", Some('n'), Some("limit"), 0, usize::MAX),
    FlagSpec::usize_range("fetch", None, Some("fetch"), 0, usize::MAX),
    FlagSpec::usize_range("max_chars", None, Some("max-chars"), 0, usize::MAX),
    FlagSpec::u64_range("timeout", None, Some("timeout"), 0, u64::MAX),
];

struct WebsearchCommand {
    stats: Arc<ExecStats>,
}

impl ShellCommand for WebsearchCommand {
    fn execute(&self, context: ShellCommandContext) -> LocalBoxFuture<'static, ExecuteResult> {
        self.stats.used_builtin.store(true, Ordering::Relaxed);
        let stats = self.stats.clone();
        async move {
            let args = arg_strings(&context.args);
            let stdout = context.stdout;
            let stderr = context.stderr;

            let env = context.state.env_vars().clone();
            let opts = match parse_websearch_args(&args) {
                Ok(Some(o)) => o,
                Ok(None) => {
                    write_pipes_async(stdout, stderr, WEBSEARCH_USAGE.as_bytes().to_vec(), Vec::new()).await;
                    return ExecuteResult::from_exit_code(0);
                }
                Err(msg) => {
                    return async_err_continue(stdout, stderr, msg, 2, Vec::new()).await;
                }
            };

            let res = web::run_websearch_with_env(opts, &env).await;
            stats.meta.lock().web_tag = Some(res.web_tag);
            stats
                .web_hits
                .fetch_add(res.fetched_pages.max(1), Ordering::Relaxed);
            stats
                .web_raw_bytes
                .fetch_add(res.original_bytes, Ordering::Relaxed);
            stats
                .web_cached_hits
                .fetch_add(res.cached_hits, Ordering::Relaxed);
            write_pipes_async(stdout, stderr, res.stdout.into_bytes(), res.stderr.into_bytes()).await;
            ExecuteResult::from_exit_code(res.exit_code)
        }
        .boxed_local()
    }
}

fn parse_websearch_args(args: &[String]) -> Result<Option<web::SearchOptions>, String> {
    let parsed = PosixArgParser::parse("websearch", WEBSEARCH_FLAGS, args, ParseOptions::default())?;
    if parsed.has("help") {
        return Ok(None);
    }
    let limit = parsed.last_usize("limit").unwrap_or(8);
    let fetch_count = parsed.last_usize("fetch").unwrap_or(0);
    let query_parts = parsed.positionals();
    if query_parts.is_empty() {
        return Err(
            "websearch: missing query (usage: websearch <query> [-n 8] [--fetch N] [--max-chars N])"
                .to_string(),
        );
    }
    let effective_limit = limit.max(fetch_count).max(1);
    Ok(Some(web::SearchOptions {
        query: query_parts.join(" "),
        limit: effective_limit,
        fetch_count,
        max_chars: parsed.last_usize("max_chars"),
        fresh: parsed.has("fresh"),
        timeout_ms: parsed.last_u64("timeout"),
    }))
}

struct ExternalWinCommand {
    command_name: String,
    ctx: ExecCtx,
    deadline: Option<Instant>,
    /// Pre-resolved executable (the fallback probe already walked PATH).
    resolved_exe: Option<PathBuf>,
}

/// Records capture truncation that happened INSIDE a pipeline stage (the
/// stage's own output was cut before the next stage or the outer capture saw
/// it) as one footer hint, never as bytes in the stage's stderr stream.
fn note_nested_truncation(stats: &ExecStats, name: &str, dropped_stdout: u64, dropped_stderr: u64) {
    if dropped_stdout == 0 && dropped_stderr == 0 {
        return;
    }
    let cap_mib = runner_win::MAX_PIPE_CAPTURE_BYTES / (1024 * 1024);
    let note = format!(
        "'{name}' output exceeded the {cap_mib} MiB capture cap ({dropped_stdout} stdout / {dropped_stderr} stderr bytes dropped)"
    );
    let mut meta = stats.meta.lock();
    meta.hint = Some(match meta.hint.take() {
        Some(prev) if !prev.is_empty() => format!("{prev} · {note}"),
        _ => note,
    });
}

/// Fail-closed classifier for external commands that are guaranteed not to mutate the workspace.
/// Returning `false` triggers synchronous workspace cache invalidation after execution.
pub(super) fn is_readonly_external(cmd_name: &str, args: &[OsString]) -> bool {
    if args.len() == 1
        && matches!(
            args[0].to_str(),
            Some("--version" | "-V" | "--help" | "-h")
        )
    {
        return true;
    }

    let base = cmd_name
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or(cmd_name)
        .to_ascii_lowercase();
    let stem = base
        .strip_suffix(".exe")
        .or_else(|| base.strip_suffix(".cmd"))
        .or_else(|| base.strip_suffix(".bat"))
        .unwrap_or(&base);

    if matches!(
        stem,
        "rg" | "where"
            | "whoami"
            | "hostname"
            | "ver"
            | "systeminfo"
            | "tasklist"
            | "findstr"
            | "fc"
            | "ipconfig"
            | "netstat"
    ) {
        return true;
    }

    let mut str_args = Vec::with_capacity(args.len());
    for a in args {
        let Some(s) = a.to_str() else {
            return false;
        };
        str_args.push(s);
    }

    match stem {
        "rustc" => {
            return !str_args.is_empty()
                && (str_args.iter().all(|a| {
                    matches!(
                        *a,
                        "-vV" | "-V" | "--version" | "--help" | "-h" | "--print" | "--explain"
                    ) || a.starts_with("--print=")
                        || a.starts_with("--explain=")
                }) || (str_args.len() == 2 && matches!(str_args[0], "--print" | "--explain")));
        }
        "cargo" => {
            // Walk only known valueless/inline global flags so `-C <dir>` or
            // `--manifest-path metadata build` cannot masquerade as a read-only subcommand.
            let mut idx = 0;
            let mut global_locked = false;
            while idx < str_args.len() {
                let a = str_args[idx];
                if matches!(a, "--locked" | "--frozen") {
                    global_locked = true;
                    idx += 1;
                } else if matches!(
                    a,
                    "-q" | "--quiet" | "-v" | "-vv" | "--verbose" | "--offline"
                ) || a.starts_with("--color=")
                {
                    idx += 1;
                } else if matches!(a, "-V" | "--version" | "-h" | "--help" | "--list")
                    && idx + 1 == str_args.len()
                {
                    return true;
                } else if a.starts_with('-') {
                    return false;
                } else {
                    break;
                }
            }
            let Some(&sub) = str_args.get(idx) else {
                return false;
            };
            let rest = &str_args[idx + 1..];
            let has_lock_guard = global_locked
                || rest.iter().any(|a| matches!(*a, "--locked" | "--frozen"));
            return match sub {
                "locate-project" | "verify-project" | "read-manifest" | "version" | "help" => true,
                "metadata" => {
                    has_lock_guard || rest.contains(&"--no-deps")
                }
                "tree" | "pkgid" => has_lock_guard,
                _ => false,
            };
        }
        "docker" => {
            let first = str_args.first().copied();
            let second = str_args.get(1).copied();
            return match (first, second) {
                (Some("ps" | "images" | "inspect" | "logs" | "version" | "info"), _) => true,
                (Some("network" | "volume"), Some("ls" | "inspect")) => true,
                (Some("compose"), Some("ps" | "images" | "logs")) => true,
                (Some("compose"), Some("config")) => !str_args[2..].iter().any(|a| {
                    matches!(*a, "-o" | "--output")
                        || a.starts_with("-o=")
                        || a.starts_with("--output=")
                }),
                _ => false,
            };
        }
        "gh" => {
            let first = str_args.first().copied();
            let second = str_args.get(1).copied();
            return matches!(
                (first, second),
                (Some("status"), _)
                    | (Some("auth"), Some("status"))
                    | (Some("pr"), Some("view" | "list" | "status" | "diff" | "checks"))
                    | (Some("issue"), Some("view" | "list" | "status"))
                    | (Some("repo" | "run" | "release"), Some("view" | "list"))
            );
        }
        "kubectl" => {
            let first = str_args.first().copied();
            let second = str_args.get(1).copied();
            return matches!(
                (first, second),
                (
                    Some("get" | "describe" | "logs" | "cluster-info" | "version"),
                    _
                ) | (Some("config"), Some("view" | "current-context" | "get-contexts"))
            );
        }
        "npm" | "pnpm" | "yarn" => {
            let first = str_args.first().copied();
            let second = str_args.get(1).copied();
            return matches!(
                (first, second),
                (
                    Some(
                        "ls" | "list"
                            | "outdated"
                            | "view"
                            | "info"
                            | "why"
                            | "root"
                            | "prefix"
                            | "bin"
                    ),
                    _
                ) | (Some("config"), Some("get" | "list"))
            );
        }
        "pip" | "pip3" => {
            return matches!(
                str_args.first().copied(),
                Some("list" | "show" | "freeze" | "check")
            );
        }
        "uv" => {
            let first = str_args.first().copied();
            let second = str_args.get(1).copied();
            return matches!(
                (first, second),
                (Some("version" | "--version" | "-V"), _)
                    | (Some("pip"), Some("list" | "show" | "freeze" | "check"))
                    | (Some("python" | "tool"), Some("list"))
            );
        }
        "go" => {
            return match str_args.first().copied() {
                Some("version") => true,
                Some("env") => !str_args[1..].iter().any(|a| {
                    matches!(*a, "-w" | "-u")
                        || a.starts_with("-w=")
                        || a.starts_with("-u=")
                }),
                _ => false,
            };
        }
        "dotnet" => {
            return str_args.len() == 1
                && matches!(
                    str_args[0],
                    "--info" | "--list-sdks" | "--list-runtimes" | "--version"
                );
        }
        "sc" => {
            return matches!(
                str_args.first().copied(),
                Some("query" | "queryex" | "qc")
            );
        }
        "git" => {}
        _ => return false,
    }

    let mut i = 0;
    while i < str_args.len() {
        let a = str_args[i];
        if matches!(a, "-C" | "-c" | "--git-dir" | "--work-tree") {
            i += 2;
            continue;
        }
        if a == "--no-pager"
            || a.starts_with("--git-dir=")
            || a.starts_with("--work-tree=")
            || a.starts_with("-C")
            || a.starts_with("-c")
        {
            i += 1;
            continue;
        }
        if a.starts_with('-') {
            return false;
        }
        break;
    }

    let Some(&sub) = str_args.get(i) else {
        return false;
    };
    let rest = &str_args[i + 1..];

    match sub {
        "status" | "log" | "diff" | "show" | "rev-parse" | "ls-files" | "ls-tree" | "blame"
        | "describe" | "shortlog" | "cat-file" => {
            !rest
                .iter()
                .any(|a| *a == "--output" || a.starts_with("--output="))
        }
        "branch" => {
            rest.is_empty()
                || rest.iter().all(|a| {
                    matches!(
                        *a,
                        "-l" | "--list"
                            | "-a"
                            | "--all"
                            | "-r"
                            | "--remotes"
                            | "--show-current"
                            | "-v"
                            | "-vv"
                            | "--verbose"
                    )
                })
        }
        "tag" => {
            rest.is_empty()
                || (rest.iter().any(|a| matches!(*a, "-l" | "--list"))
                    && !rest.iter().any(|a| {
                        a.starts_with('-')
                            && !matches!(
                                *a,
                                "-l" | "--list"
                                    | "-n"
                                    | "--sort"
                                    | "--contains"
                                    | "--merged"
                                    | "--no-merged"
                            )
                            && !a.starts_with("--sort=")
                    }))
        }
        "remote" => rest.is_empty() || rest.iter().all(|a| matches!(*a, "-v" | "--verbose")),
        "config" => {
            let has_read_op = rest
                .iter()
                .any(|a| matches!(*a, "--get" | "--get-all" | "--list" | "-l"));
            let has_write_flag = rest.iter().any(|a| {
                matches!(
                    *a,
                    "--add"
                        | "--replace-all"
                        | "--unset"
                        | "--unset-all"
                        | "--rename-section"
                        | "--remove-section"
                        | "-e"
                        | "--edit"
                )
            });
            has_read_op && !has_write_flag
        }
        _ => false,
    }
}

impl ShellCommand for ExternalWinCommand {
    fn execute(&self, context: ShellCommandContext) -> LocalBoxFuture<'static, ExecuteResult> {
        self.ctx.stats.used_external.store(true, Ordering::Relaxed);
        self.ctx.record_fallback_from_env(context.state.env_vars());
        let command_name = self.command_name.clone();
        let ctx = self.ctx.clone();
        let deadline = self.deadline;
        let resolved_exe = self.resolved_exe.clone();

        async move {
            if let Some(code) = context.state.kill_signal().aborted_code() {
                return ExecuteResult::from_exit_code(code);
            }
            let cwd = context.state.cwd().clone();
            let env = context.state.env_vars().clone();
            let args = context.args;
            let has_stdin = stdin_is_connected(&context.stdin);
            let stdin_opt = if has_stdin {
                Some(PipeReadAdapter(context.stdin))
            } else {
                None
            };
            let mut stdout = context.stdout;
            let mut stderr = context.stderr;

            let stats_for_ext = ctx.stats.clone();
            let abort_ev = ctx.abort_event.clone();
            let code = tokio::task::spawn_blocking(move || {
                let resolved = match resolved_exe {
                    Some(p) => Ok(p),
                    None => runner_win::resolve_executable(OsStr::new(&command_name), &cwd, &env),
                };
                let exe = match resolved {
                    Ok(p) => p,
                    Err(msg) => {
                        let _ = stderr.write_line(&msg);
                        return if msg.contains("command not found") { 127 } else { 1 };
                    }
                };
                let res = runner_win::run_external(
                    &exe,
                    &args,
                    &cwd,
                    &env,
                    stdin_opt,
                    deadline,
                    &stats_for_ext.abort_flag,
                    abort_ev.as_deref(),
                );
                if !is_readonly_external(&command_name, &args) {
                    workspace_cache::global().invalidate_tree(ctx.root.as_deref().unwrap_or(&cwd));
                }
                match res {
                    Ok(ext) => {
                        if ext.reaped_helpers > 0 {
                            stats_for_ext
                                .reaped_helpers
                                .fetch_add(ext.reaped_helpers, Ordering::Relaxed);
                        }
                        if ext.timed_out {
                            stats_for_ext.timed_out.store(true, Ordering::Relaxed);
                        }
                        note_nested_truncation(
                            &stats_for_ext,
                            &command_name,
                            ext.truncated_stdout_bytes,
                            ext.truncated_stderr_bytes,
                        );
                        if !ext.stdout.is_empty() {
                            let _ = stdout.write_all(&ext.stdout);
                        }
                        if !ext.stderr.is_empty() {
                            let _ = stderr.write_all(&ext.stderr);
                        }
                        ext.exit_code
                    }
                    Err(msg) => {
                        let _ = stderr.write_line(&msg);
                        1
                    }
                }
            })
            .await
            .unwrap_or(1);

            ExecuteResult::from_exit_code(code)
        }
        .boxed_local()
    }
}

// ============================================================================
// Command Execution & Dispatch
// ============================================================================

fn format_shell_parse_error(err: impl std::fmt::Display) -> String {
    let raw = err.to_string();
    if raw.contains("Unsupported reserved word") {
        format!(
            "shell parse error: {raw}\nHint: fastsh uses a subset POSIX parser (no `if`/`for`/`while`/`until`/`case` or shell functions); fan out multi-target checks with `run_batch` (`cmds`) or fall back to the native shell."
        )
    } else {
        format!("shell parse error: {raw}")
    }
}

/// Runs a single command string in `deno_task_shell` with embedded multi-threaded built-ins.
pub async fn run_command(
    cmd: &str,
    cwd: Option<&str>,
    timeout_ms: Option<u64>,
) -> anyhow::Result<RunOutput> {
    run_command_with_root(cmd, cwd, timeout_ms, None).await
}

/// Runs a single command string, optionally fenced inside canonical `root`.
pub async fn run_command_with_root(
    cmd: &str,
    cwd: Option<&str>,
    timeout_ms: Option<u64>,
    root: Option<&Path>,
) -> anyhow::Result<RunOutput> {
    run_command_with_root_cancel(cmd, cwd, timeout_ms, root, None).await
}

/// Runs a single CLI command string, skipping dead cache/watcher setup on direct one-shot built-ins.
/// Forwards this process's stdin per [`CliStdinMode::Auto`].
#[cfg(test)]
pub async fn run_cli_command_with_root(
    cmd: &str,
    cwd: Option<&str>,
    timeout_ms: Option<u64>,
    root: Option<&Path>,
) -> anyhow::Result<RunOutput> {
    run_cli_command_with_root_str_cwd_and_stdin(cmd, cwd, root, timeout_ms, CliStdinMode::Auto)
        .await
}

/// Whether CLI `fastsh run` hands this process's stdin to the command (#181).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum CliStdinMode {
    /// Forward only redirected/piped stdin (`FILE_TYPE_DISK` / `FILE_TYPE_PIPE`); a console,
    /// `NUL`, other character devices, or an unknown/absent handle leave stdin on `NUL`.
    #[default]
    Auto,
    /// Forward any valid stdin handle except `FILE_TYPE_UNKNOWN` (explicit opt-in).
    // Selected by the CLI flag that Wave 2 wires in `main.rs`.
    #[allow(dead_code)]
    Force,
    /// Never forward: stdin stays on `NUL`.
    Disabled,
}

/// Duplicates this process's stdin as a `ShellPipeReader` when `mode` allows it. Fallible
/// end to end: a NULL / invalid / failing-to-duplicate handle yields `None` (never panics
/// like `ShellPipeReader::stdin()`), and nothing is read here.
fn forwarded_cli_stdin(mode: CliStdinMode) -> Option<ShellPipeReader> {
    use std::os::windows::io::{AsRawHandle, BorrowedHandle};
    use windows_sys::Win32::Foundation::{GetLastError, ERROR_BROKEN_PIPE};
    use windows_sys::Win32::Storage::FileSystem::{
        GetFileType, FILE_TYPE_DISK, FILE_TYPE_PIPE, FILE_TYPE_UNKNOWN,
    };
    use windows_sys::Win32::System::Pipes::PeekNamedPipe;
    if mode == CliStdinMode::Disabled {
        return None;
    }
    let raw = std::io::stdin().as_raw_handle();
    if raw.is_null() || raw as isize == -1 {
        return None;
    }
    // SAFETY: `raw` is this process's live standard input handle (checked non-NULL and
    // not INVALID_HANDLE_VALUE); GetFileType only queries it.
    let file_type = unsafe { GetFileType(raw as _) };
    let forward = match mode {
        CliStdinMode::Auto => match file_type {
            FILE_TYPE_DISK => true,
            FILE_TYPE_PIPE => {
                // Agent harnesses (Node `stdio: 'pipe'`, Python `stdin=PIPE`) often leave an
                // open idle pipe attached to child processes. Peek once, with a 5 ms grace
                // re-peek for fast shell pipelines (`echo hi | fastsh run ...`), and fall back
                // to NUL when the pipe stays empty and open; callers with slow producers pass
                // `--stdin` (`CliStdinMode::Force`).
                let pipe_has_input_or_eof = || -> bool {
                    let mut avail: u32 = 0;
                    // SAFETY: `raw` is our live stdin pipe handle; null output pointers are allowed.
                    let ok = unsafe {
                        PeekNamedPipe(
                            raw as _,
                            std::ptr::null_mut(),
                            0,
                            std::ptr::null_mut(),
                            &mut avail,
                            std::ptr::null_mut(),
                        )
                    };
                    if ok != 0 {
                        avail > 0
                    } else {
                        unsafe { GetLastError() == ERROR_BROKEN_PIPE }
                    }
                };
                if pipe_has_input_or_eof() {
                    true
                } else {
                    std::thread::sleep(Duration::from_millis(5));
                    pipe_has_input_or_eof()
                }
            }
            _ => false,
        },
        CliStdinMode::Force => file_type != FILE_TYPE_UNKNOWN,
        CliStdinMode::Disabled => false,
    };
    if !forward {
        return None;
    }
    // SAFETY: the handle stays open for the whole process lifetime (std never closes
    // the std handles), so borrowing it for the duplicate call is sound.
    let owned = unsafe { BorrowedHandle::borrow_raw(raw) }
        .try_clone_to_owned()
        .ok()?;
    if file_type == FILE_TYPE_DISK {
        // A regular file: `stdin_is_connected` reports it via file metadata.
        Some(ShellPipeReader::from_std(File::from(owned)))
    } else {
        // Pipes (and forced character devices) read like an OS pipe.
        Some(ShellPipeReader::from_raw(std::io::PipeReader::from(owned)))
    }
}

/// CLI `fastsh run` entry point with explicit stdin forwarding control.
pub async fn run_cli_command_with_root_and_stdin(
    cmd: &str,
    cwd: Option<&Path>,
    root: Option<&Path>,
    timeout_ms: Option<u64>,
    stdin_mode: CliStdinMode,
) -> anyhow::Result<RunOutput> {
    let cwd_str = cwd.map(|p| p.to_string_lossy().into_owned());
    run_cli_command_with_root_str_cwd_and_stdin(
        cmd,
        cwd_str.as_deref(),
        root,
        timeout_ms,
        stdin_mode,
    )
    .await
}

async fn run_cli_command_with_root_str_cwd_and_stdin(
    cmd: &str,
    cwd: Option<&str>,
    root: Option<&Path>,
    timeout_ms: Option<u64>,
    stdin_mode: CliStdinMode,
) -> anyhow::Result<RunOutput> {
    run_command_core(
        cmd,
        cwd,
        timeout_ms,
        root,
        None,
        Vec::new(),
        None,
        true,
        forwarded_cli_stdin(stdin_mode),
    )
    .await
}

/// Runs a single command string with optional `--root` fence and cooperative cancellation.
pub async fn run_command_with_root_cancel(
    cmd: &str,
    cwd: Option<&str>,
    timeout_ms: Option<u64>,
    root: Option<&Path>,
    cancel: Option<CancelHandle>,
) -> anyhow::Result<RunOutput> {
    run_command_with_root_env_and_files_cancel(
        cmd,
        cwd,
        timeout_ms,
        root,
        None,
        Vec::new(),
        cancel,
    )
    .await
}

fn quick_error_output(start: Instant, msg: &str, exit_code: i32) -> RunOutput {
    let elapsed = start.elapsed();
    RunOutput {
        stdout: String::new(),
        raw_stdout_bytes: None,
        stderr: if msg.ends_with('\n') {
            msg.to_string()
        } else {
            format!("{msg}\n")
        },
        exit_code,
        elapsed_ms: elapsed.as_millis(),
        elapsed_us: elapsed.as_micros(),
        used_builtin: true,
        used_external: false,
        reaped_helpers: 0,
        timed_out: false,
        web_tag: None,
        hint: None,
        source_ref: None,
        web_raw_bytes: 0,
        web_hits: 0,
        web_cached_hits: 0,
    }
}

#[cfg(test)]
thread_local! {
    /// Counts commands claimed by `try_direct_builtin`. Thread-local because
    /// `#[tokio::test]` defaults to a current-thread runtime, so the test body
    /// and the dispatch run on the same thread while parallel tests stay isolated.
    static DIRECT_BUILTIN_HITS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static DIRECT_EXTERNAL_HITS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
pub(super) fn direct_builtin_hits() -> usize {
    DIRECT_BUILTIN_HITS.with(|hits| hits.get())
}

#[cfg(test)]
pub(super) fn reset_direct_builtin_hits() {
    DIRECT_BUILTIN_HITS.with(|hits| hits.set(0));
}

#[cfg(test)]
pub(super) fn direct_external_hits() -> usize {
    DIRECT_EXTERNAL_HITS.with(|hits| hits.get())
}

#[cfg(test)]
pub(super) fn reset_direct_external_hits() {
    DIRECT_EXTERNAL_HITS.with(|hits| hits.set(0));
}

/// Assembles a `RunOutput` from the shared stats, matching the deno path's
/// field population exactly.
fn direct_run_output(
    start: Instant,
    exit_code: i32,
    stdout: String,
    mut stderr: String,
    stats: &ExecStats,
) -> RunOutput {
    crate::encoding::append_lossy_encoding_warning(
        &mut stderr,
        stats.lossy_replacements.load(Ordering::Relaxed),
    );
    let elapsed = start.elapsed();
    let (raw_stdout_bytes, web_tag, hint, source_ref) = {
        let mut meta = stats.meta.lock();
        (
            meta.raw_stdout_bytes.take(),
            meta.web_tag.clone(),
            meta.hint.clone(),
            meta.source_ref.clone(),
        )
    };
    RunOutput {
        stdout,
        raw_stdout_bytes,
        stderr,
        exit_code,
        elapsed_ms: elapsed.as_millis(),
        elapsed_us: elapsed.as_micros(),
        used_builtin: stats.used_builtin.load(Ordering::Relaxed),
        used_external: stats.used_external.load(Ordering::Relaxed),
        reaped_helpers: stats.reaped_helpers.load(Ordering::Relaxed),
        timed_out: stats.timed_out.load(Ordering::Relaxed),
        web_tag,
        hint,
        source_ref,
        web_raw_bytes: stats.web_raw_bytes.load(Ordering::Relaxed),
        web_hits: stats.web_hits.load(Ordering::Relaxed),
        web_cached_hits: stats.web_cached_hits.load(Ordering::Relaxed),
    }
}

fn is_reserved_shell_command(lower: &str) -> bool {
    matches!(
        lower,
        "source"
            | "."
            | "eval"
            | "command"
            | "builtin"
            | "type"
            | "read"
            | "shift"
            | "return"
            | "break"
            | "continue"
            | "local"
            | "declare"
            | "readonly"
            | "trap"
            | "umask"
            | "jobs"
            | "fg"
            | "bg"
            | "wait"
            | "kill"
            | "pushd"
            | "popd"
            | "dirs"
            | "alias"
            | "unalias"
            | "ulimit"
            | "exec"
            | "let"
            | "getopts"
            | "mktemp"
    )
}

#[allow(clippy::too_many_arguments)]
async fn try_direct_external(
    simple: &(String, Vec<String>),
    cwd: &Path,
    root: Option<&Path>,
    ephemeral: bool,
    start: Instant,
    timeout_ms: Option<u64>,
    cancel: Option<&CancelHandle>,
    stdin: &mut Option<ShellPipeReader>,
) -> anyhow::Result<Option<RunOutput>> {
    let (name, args) = simple;
    if name.is_empty() {
        return Ok(None);
    }
    let lower = name.to_ascii_lowercase();
    if is_reserved_shell_command(&lower) || name.eq_ignore_ascii_case(MULTI_REDIR_INTERNAL) {
        return Ok(None);
    }
    if let Some(spec) = BUILTIN_REGISTRY.iter().find(|b| b.name == lower) {
        if spec.control_flow || !is_builtin_opted_out_env(spec, None, root.is_some()) {
            return Ok(None);
        }
    }
    // Preserve live FASTSH_NO_BUILTIN propagation to nested child processes.
    if std::env::var_os("FASTSH_NO_BUILTIN").is_some() {
        return Ok(None);
    }

    let stats = Arc::new(ExecStats::default());
    stats.used_external.store(true, Ordering::Relaxed);
    #[cfg(test)]
    DIRECT_EXTERNAL_HITS.with(|hits| hits.set(hits.get() + 1));

    if cancel.is_some_and(CancelHandle::is_cancelled) {
        return Ok(Some(direct_run_output(
            start,
            124,
            String::new(),
            String::new(),
            &stats,
        )));
    }
    if timeout_ms == Some(0) {
        stats.timed_out.store(true, Ordering::Release);
        stats.abort_flag.store(true, Ordering::Release);
        return Ok(Some(direct_run_output(
            start,
            124,
            String::new(),
            String::new(),
            &stats,
        )));
    }

    let watch = cancel.is_some() || timeout_ms.is_some();
    let abort_event = if watch {
        runner_win::create_manual_reset_event().ok().map(Arc::new)
    } else {
        None
    };
    let deadline = timeout_ms.map(|ms| start + Duration::from_millis(ms));
    let name_owned = name.clone();
    let os_args: Vec<OsString> = args.iter().map(OsString::from).collect();
    let cwd_owned = cwd.to_path_buf();
    let inv_root = root.map(|p| p.to_path_buf()).unwrap_or_else(|| cwd.to_path_buf());
    let stats_for_ext = stats.clone();
    let abort_ev_for_ext = abort_event.clone();
    let proc_env = runner_win::cached_process_env_ref();
    let ext_stdin = stdin.take().map(PipeReadAdapter);

    let mut handle = tokio::task::spawn_blocking(move || -> (i32, String, String) {
        let exe = match runner_win::resolve_executable(OsStr::new(&name_owned), &cwd_owned, proc_env) {
            Ok(p) => p,
            Err(msg) => {
                let code = if msg.contains("command not found") { 127 } else { 1 };
                return (code, String::new(), format!("{msg}\n"));
            }
        };
        let res = runner_win::run_external(
            &exe,
            &os_args,
            &cwd_owned,
            proc_env,
            ext_stdin,
            deadline,
            &stats_for_ext.abort_flag,
            abort_ev_for_ext.as_deref(),
        );
        if !is_readonly_external(&name_owned, &os_args) {
            workspace_cache::global().invalidate_tree(&inv_root);
        }
        match res {
            Ok(ext) => {
                if ext.reaped_helpers > 0 {
                    stats_for_ext
                        .reaped_helpers
                        .fetch_add(ext.reaped_helpers, Ordering::Relaxed);
                }
                if ext.timed_out {
                    stats_for_ext.timed_out.store(true, Ordering::Relaxed);
                }
                let pref = crate::encoding::fallback_preference_from_env_map(None);
                let (dec_out, raw_bin) = decode_top_level_stdout(ext.stdout, pref, ephemeral);
                stats_for_ext.meta.lock().raw_stdout_bytes = raw_bin;
                let dec_err = crate::encoding::decode_vec_smart(ext.stderr, pref, true);
                let lost = dec_out.invalid_sequences + dec_err.invalid_sequences;
                if lost > 0 {
                    stats_for_ext
                        .lossy_replacements
                        .fetch_add(lost, Ordering::Relaxed);
                }
                let mut err_text = dec_err.text;
                append_capture_truncation_notice(
                    &mut err_text,
                    ext.truncated_stdout_bytes,
                    ext.truncated_stderr_bytes,
                );
                (ext.exit_code, dec_out.text, err_text)
            }
            Err(msg) => (1, String::new(), format!("{msg}\n")),
        }
    });

    let (exit_code, stdout, stderr) = if !watch {
        handle
            .await
            .map_err(|e| anyhow::anyhow!("direct external task failed: {e}"))?
    } else {
        enum RaceOutcome {
            Done(Result<(i32, String, String), tokio::task::JoinError>),
            Cancelled,
            TimedOut,
        }
        let cancel_fut = async {
            match cancel {
                Some(c) => c.cancelled().await,
                None => std::future::pending::<()>().await,
            }
        };
        let timeout_fut = async {
            match timeout_ms {
                Some(ms) => tokio::time::sleep(Duration::from_millis(ms)).await,
                None => std::future::pending::<()>().await,
            }
        };
        let outcome = tokio::select! {
            res = &mut handle => RaceOutcome::Done(res),
            _ = cancel_fut => RaceOutcome::Cancelled,
            _ = timeout_fut => RaceOutcome::TimedOut,
        };
        match outcome {
            RaceOutcome::Done(res) => res
                .map_err(|e| anyhow::anyhow!("direct external task failed: {e}"))?,
            aborted @ (RaceOutcome::Cancelled | RaceOutcome::TimedOut) => {
                if matches!(aborted, RaceOutcome::TimedOut) {
                    stats.timed_out.store(true, Ordering::Release);
                }
                stats.abort_flag.store(true, Ordering::Release);
                if let Some(ref ev) = abort_event {
                    runner_win::signal_event(ev);
                }
                match tokio::time::timeout(Duration::from_millis(120), &mut handle).await {
                    Ok(Ok((_, out, err))) => (124, out, err),
                    Ok(Err(join_err)) => return Err(join_err.into()),
                    Err(_elapsed) => (124, String::new(), String::new()),
                }
            }
        }
    };

    let exit_code = if stats.timed_out.load(Ordering::Relaxed)
        || stats.abort_flag.load(Ordering::Relaxed)
    {
        124
    } else {
        exit_code
    };
    Ok(Some(direct_run_output(
        start, exit_code, stdout, stderr, &stats,
    )))
}

/// stderr prefix of the built-in jq's "valid jq, but not implemented here"
/// rejection (exit 3); the direct path retries those on an external `jq`.
const JQ_UNSUPPORTED_PREFIX: &str = "jq: unsupported in built-in jq:";

/// Runs the external binary a direct-path built-in deferred to and returns
/// `(exit_code, stdout, stderr)` with the `[fastsh: ... falling back ...]`
/// notice prefixed to stderr. The blocking child is raced against the client
/// cancel and the deadline (#24): an abort sets `abort_flag`, signals the
/// abort event (created here when the built-in tier had none), and gives the
/// child a short grace to be reaped before reporting 124.
#[allow(clippy::too_many_arguments)]
async fn run_direct_external_fallback(
    lower: &str,
    exe: PathBuf,
    args: Vec<String>,
    reason: &str,
    cwd: &Path,
    proc_env: HashMap<OsString, OsString>,
    ctx: &ExecCtx,
    start: Instant,
    timeout_ms: Option<u64>,
    cancel: Option<&CancelHandle>,
    stdin: Option<ShellPipeReader>,
) -> anyhow::Result<(i32, String, String)> {
    let stats = &ctx.stats;
    let os_args: Vec<OsString> = args.into_iter().map(OsString::from).collect();
    let readonly_ext = is_readonly_external(lower, &os_args);
    let invalidate_root = ctx.root.as_deref().unwrap_or(cwd).to_path_buf();
    let watch = cancel.is_some() || timeout_ms.is_some();
    let abort_event = match ctx.abort_event.clone() {
        Some(ev) => Some(ev),
        None if watch => runner_win::create_manual_reset_event().ok().map(Arc::new),
        None => None,
    };
    let ext_deadline = timeout_ms.map(|ms| start + Duration::from_millis(ms));
    let cwd_owned = cwd.to_path_buf();
    let stats_ext = Arc::clone(stats);
    let event_ext = abort_event.clone();
    let ext_stdin = stdin.map(PipeReadAdapter);
    let mut handle = tokio::task::spawn_blocking(move || {
        runner_win::run_external(
            &exe,
            &os_args,
            &cwd_owned,
            &proc_env,
            ext_stdin,
            ext_deadline,
            &stats_ext.abort_flag,
            event_ext.as_deref(),
        )
    });
    let ext_res = if !watch {
        handle
            .await
            .map_err(|e| anyhow::anyhow!("direct external fallback failed: {e}"))?
    } else {
        enum ExtRace {
            Done(Result<Result<runner_win::ExternalResult, String>, tokio::task::JoinError>),
            Cancelled,
            TimedOut,
        }
        let cancel_fut = async {
            match cancel {
                Some(c) => c.cancelled().await,
                None => std::future::pending::<()>().await,
            }
        };
        let timeout_fut = async {
            match ext_deadline {
                Some(dl) => tokio::time::sleep(dl.saturating_duration_since(Instant::now())).await,
                None => std::future::pending::<()>().await,
            }
        };
        let outcome = tokio::select! {
            res = &mut handle => ExtRace::Done(res),
            _ = cancel_fut => ExtRace::Cancelled,
            _ = timeout_fut => ExtRace::TimedOut,
        };
        match outcome {
            ExtRace::Done(res) => {
                res.map_err(|e| anyhow::anyhow!("direct external fallback failed: {e}"))?
            }
            aborted @ (ExtRace::Cancelled | ExtRace::TimedOut) => {
                // Client cancel leaves `timed_out` false; deadline expiry sets
                // both, matching the built-in race above and the deno path.
                let is_timeout = matches!(aborted, ExtRace::TimedOut);
                if is_timeout {
                    stats.timed_out.store(true, Ordering::Release);
                }
                stats.abort_flag.store(true, Ordering::Release);
                if let Some(ref ev) = abort_event {
                    runner_win::signal_event(ev);
                }
                match tokio::time::timeout(Duration::from_millis(120), &mut handle).await {
                    Ok(Ok(Ok(mut r))) => {
                        r.exit_code = 124;
                        r.timed_out = is_timeout;
                        Ok(r)
                    }
                    Ok(Ok(Err(e))) => Err(e),
                    Ok(Err(join_err)) => return Err(join_err.into()),
                    Err(_elapsed) => Ok(runner_win::ExternalResult {
                        stdout: Vec::new(),
                        stderr: Vec::new(),
                        exit_code: 124,
                        reaped_helpers: 0,
                        timed_out: is_timeout,
                        truncated_stdout_bytes: 0,
                        truncated_stderr_bytes: 0,
                    }),
                }
            }
        }
    };
    if !readonly_ext {
        workspace_cache::global().invalidate_tree(&invalidate_root);
    }
    stats.used_builtin.store(false, Ordering::Relaxed);
    match ext_res {
        Ok(ext) => {
            if ext.reaped_helpers > 0 {
                stats
                    .reaped_helpers
                    .fetch_add(ext.reaped_helpers, Ordering::Relaxed);
            }
            if ext.timed_out {
                stats.timed_out.store(true, Ordering::Relaxed);
            }
            let pref = ctx.fallback_preference();
            let (dec_out, raw_bin) = decode_top_level_stdout(ext.stdout, pref, stats.ephemeral);
            stats.meta.lock().raw_stdout_bytes = raw_bin;
            let dec_err = crate::encoding::decode_vec_smart(ext.stderr, pref, true);
            ctx.record_lossy_replacements(dec_out.invalid_sequences + dec_err.invalid_sequences);
            let mut ext_err = dec_err.text;
            append_capture_truncation_notice(
                &mut ext_err,
                ext.truncated_stdout_bytes,
                ext.truncated_stderr_bytes,
            );
            Ok((
                ext.exit_code,
                dec_out.text,
                format!("[fastsh: {reason} — falling back to external '{lower}']\n{ext_err}"),
            ))
        }
        Err(msg) => Ok((1, String::new(), format!("{msg}\n"))),
    }
}

#[allow(clippy::too_many_arguments)]
async fn try_direct_builtin(
    list: &SequentialList,
    cwd: &Path,
    root: Option<&Path>,
    allowed_read_files: &Arc<Vec<PathBuf>>,
    ephemeral: bool,
    start: Instant,
    timeout_ms: Option<u64>,
    cancel: Option<&CancelHandle>,
    stdin: &mut Option<ShellPipeReader>,
) -> anyhow::Result<Option<RunOutput>> {
    let Some((name, args)) = literal_simple_command(list) else {
        return Ok(None);
    };
    let lower = name.to_ascii_lowercase();
    let Some(spec) = BUILTIN_REGISTRY.iter().find(|b| b.name == lower) else {
        return Ok(None);
    };
    if spec.direct_tier == DirectTier::None
        || (spec.case_sensitive_deno && name != lower)
        || (lower == "pwd" && args.iter().any(|a| a.starts_with('-')))
        || is_builtin_opted_out_env(spec, None, root.is_some())
    {
        return Ok(None);
    }
    let mut stats_init = ExecStats::default();
    stats_init.used_builtin.store(true, Ordering::Relaxed);
    stats_init.ephemeral = ephemeral;
    let stats = Arc::new(stats_init);
    #[cfg(test)]
    DIRECT_BUILTIN_HITS.with(|hits| hits.set(hits.get() + 1));

    // A cancel that arrived before dispatch must short-circuit, exactly like
    // the deno path's cancel branch (124, not a timeout).
    if cancel.is_some_and(CancelHandle::is_cancelled) {
        return Ok(Some(direct_run_output(
            start,
            124,
            String::new(),
            String::new(),
            &stats,
        )));
    }

    // A zero deadline is deterministic: no thread is spawned and the result is
    // a timeout for both tiers (pre-cancel above still wins with timed_out=false).
    if timeout_ms == Some(0) {
        stats.timed_out.store(true, Ordering::Release);
        stats.abort_flag.store(true, Ordering::Release);
        return Ok(Some(direct_run_output(
            start,
            124,
            String::new(),
            String::new(),
            &stats,
        )));
    }

    let watch = cancel.is_some() || timeout_ms.is_some();
    // Only the Fast tier can be interrupted mid-flight; Instant builtins are
    // O(1) and stay inline. Zero-cancel CLI runs create no event at all.
    let abort_event = if spec.direct_tier == DirectTier::Fast && watch {
        runner_win::create_manual_reset_event().ok().map(Arc::new)
    } else {
        None
    };
    let ctx = ExecCtx {
        stats: stats.clone(),
        root: root.map(|p| p.to_path_buf()),
        abort_event: abort_event.clone(),
        allowed_read_files: Arc::clone(allowed_read_files),
    };
    let live_fallback_pref = crate::encoding::fallback_preference_from_env_map(None);
    ctx.set_fallback_pref(live_fallback_pref);
    let mut direct_env = if spec.needs_process_env {
        runner_win::cached_process_env()
    } else {
        HashMap::new()
    };
    sync_live_env_var(&mut direct_env, "FASTSH_FALLBACK_ENCODING");
    // #112/#135: an invocation the built-in can only reject (unsupported flag,
    // or a jq construct outside the built-in grammar) goes straight to a safe
    // external binary when one is on PATH. Specs that receive the process env
    // already get this inside `dispatch_subcommand`; the rest see an empty env
    // there and could never resolve the binary. No binary: fall through and
    // let the built-in report its clear error (jq: exit 3).
    let mut pre_fallback = None;
    if !spec.needs_process_env && is_unsupported_flag_fallback_allowed(&lower, &ctx) {
        if let Some(reason) = check_unsupported_flag_for_fallback(&lower, &args) {
            let proc_env = runner_win::cached_process_env();
            match resolve_safe_external_fallback(&lower, cwd, &proc_env, &ctx) {
                Ok(exe) => {
                    pre_fallback = Some(
                        run_direct_external_fallback(
                            &lower,
                            exe,
                            args.clone(),
                            &reason,
                            cwd,
                            proc_env,
                            &ctx,
                            start,
                            timeout_ms,
                            cancel,
                            stdin.take(),
                        )
                        .await?,
                    );
                }
                // Let `dispatch_subcommand_inner` see the real PATH so it reports
                // the actual (path-free) lookup failure reason.
                Err(_) => direct_env = proc_env,
            }
        }
    }
    let stdin_for_dispatch = stdin.take();
    let (mut exit_code, mut stdout, mut stderr, mut used_external) =
        if let Some((code, out, err)) = pre_fallback {
            (code, out, err, true)
        } else if spec.direct_tier == DirectTier::Instant {
            dispatch_subcommand_top(&lower, &args, cwd, &direct_env, &ctx, stdin_for_dispatch)
        } else {
            let cwd_owned = cwd.to_path_buf();
            let lower_owned = lower.clone();
            let args_owned = args.clone();
            let ctx_owned = ctx.clone();
            let mut handle = tokio::task::spawn_blocking(move || {
                dispatch_subcommand_top(
                    &lower_owned,
                    &args_owned,
                    &cwd_owned,
                    &direct_env,
                    &ctx_owned,
                    stdin_for_dispatch,
                )
            });
            if !watch {
                handle
                    .await
                    .map_err(|e| anyhow::anyhow!("direct builtin task failed: {e}"))?
            } else {
                enum RaceOutcome {
                    Done(Result<(i32, String, String, bool), tokio::task::JoinError>),
                    Cancelled,
                    TimedOut,
                }
                let cancel_fut = async {
                    match cancel {
                        Some(c) => c.cancelled().await,
                        None => std::future::pending::<()>().await,
                    }
                };
                let timeout_fut = async {
                    match timeout_ms {
                        Some(ms) => tokio::time::sleep(Duration::from_millis(ms)).await,
                        None => std::future::pending::<()>().await,
                    }
                };
                let outcome = tokio::select! {
                    res = &mut handle => RaceOutcome::Done(res),
                    _ = cancel_fut => RaceOutcome::Cancelled,
                    _ = timeout_fut => RaceOutcome::TimedOut,
                };
                match outcome {
                    RaceOutcome::Done(res) => res
                        .map_err(|e| anyhow::anyhow!("direct builtin task failed: {e}"))?,
                    aborted @ (RaceOutcome::Cancelled | RaceOutcome::TimedOut) => {
                        // Client cancel leaves `timed_out` false; deadline expiry
                        // sets both, matching the deno path's two branches.
                        let is_timeout = matches!(aborted, RaceOutcome::TimedOut);
                        if is_timeout {
                            stats.timed_out.store(true, Ordering::Release);
                        }
                        stats.abort_flag.store(true, Ordering::Release);
                        if let Some(ref ev) = abort_event {
                            runner_win::signal_event(ev);
                        }
                        match tokio::time::timeout(Duration::from_millis(120), &mut handle).await {
                            Ok(Ok((_, out, err, used_ext))) => (124, out, err, used_ext),
                            Ok(Err(join_err)) => return Err(join_err.into()),
                            Err(_elapsed) => (124, String::new(), String::new(), false),
                        }
                    }
                }
            }
        };
    let builtin_rejected = ((exit_code == 1 || exit_code == 2)
        && stderr.contains("unsupported flag"))
        || (lower == "jq" && exit_code == 3 && stderr.starts_with(JQ_UNSUPPORTED_PREFIX));
    if !used_external
        && builtin_rejected
        && !stats.abort_flag.load(Ordering::Acquire)
        && is_unsupported_flag_fallback_allowed(&lower, &ctx)
    {
        let proc_env = runner_win::cached_process_env();
        if let Ok(exe) = resolve_safe_external_fallback(&lower, cwd, &proc_env, &ctx) {
            let reason = stderr.lines().next().unwrap_or("unsupported flag").trim().to_string();
            // The built-in already owned (and may have read) stdin: the retry gets NUL.
            (exit_code, stdout, stderr) = run_direct_external_fallback(
                &lower, exe, args, &reason, cwd, proc_env, &ctx, start, timeout_ms, cancel, None,
            )
            .await?;
            used_external = true;
        }
    }
    if used_external {
        stats.used_external.store(true, Ordering::Relaxed);
    }
    let exit_code = if exit_code == 0 && stats.arith_failed.load(Ordering::Relaxed) {
        1
    } else {
        exit_code
    };
    let exit_code = if stats.timed_out.load(Ordering::Relaxed)
        || stats.abort_flag.load(Ordering::Relaxed)
    {
        124
    } else {
        exit_code
    };
    Ok(Some(direct_run_output(
        start, exit_code, stdout, stderr, &stats,
    )))
}

/// Upper bound for caller-supplied timeouts: one year, safely below Windows
/// `Instant` overflow, Tokio's ~2.17-year timer-wheel cap, and the deno path's
/// `ms + 200` arithmetic.
pub(crate) const MAX_TIMEOUT_MS: u64 = 365 * 24 * 60 * 60 * 1_000;

pub(super) async fn run_command_with_root_env_and_files_cancel(
    cmd: &str,
    cwd: Option<&str>,
    timeout_ms: Option<u64>,
    root: Option<&Path>,
    extra_env: Option<&HashMap<OsString, OsString>>,
    allowed_read_files: Vec<PathBuf>,
    cancel: Option<CancelHandle>,
) -> anyhow::Result<RunOutput> {
    run_command_with_root_env_and_files_cancel_opts(
        cmd,
        cwd,
        timeout_ms,
        root,
        extra_env,
        allowed_read_files,
        cancel,
        false,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn run_command_with_root_env_and_files_cancel_opts(
    cmd: &str,
    cwd: Option<&str>,
    timeout_ms: Option<u64>,
    root: Option<&Path>,
    extra_env: Option<&HashMap<OsString, OsString>>,
    allowed_read_files: Vec<PathBuf>,
    cancel: Option<CancelHandle>,
    ephemeral_direct: bool,
) -> anyhow::Result<RunOutput> {
    run_command_core(
        cmd,
        cwd,
        timeout_ms,
        root,
        extra_env,
        allowed_read_files,
        cancel,
        ephemeral_direct,
        None,
    )
    .await
}

/// Shared implementation of every `run_*` entry point. `stdin` is the reader the
/// command sees (CLI forwarding); `None` connects `NUL`.
#[allow(clippy::too_many_arguments)]
async fn run_command_core(
    cmd: &str,
    cwd: Option<&str>,
    timeout_ms: Option<u64>,
    root: Option<&Path>,
    extra_env: Option<&HashMap<OsString, OsString>>,
    allowed_read_files: Vec<PathBuf>,
    cancel: Option<CancelHandle>,
    ephemeral_direct: bool,
    stdin: Option<ShellPipeReader>,
) -> anyhow::Result<RunOutput> {
    let timeout_ms = timeout_ms.map(|ms| ms.min(MAX_TIMEOUT_MS));
    let start = Instant::now();
    let root_owned = root
        .map(|r| canonicalize_clean(r).map_err(|_| blocked_root_err()))
        .transpose()
        .map_err(anyhow::Error::msg)?;
    let resolved_cwd = match (&root_owned, cwd) {
        (Some(r), None) => r.clone(),
        (Some(r), Some(raw)) if raw.trim().is_empty() => r.clone(),
        (Some(r), Some(raw)) => {
            let candidate = super::fence::resolve_arg_path(r, raw.trim());
            match super::fence::check_path_within_clean_root(r, &candidate, PathAccess::Read) {
                Ok(ok_path) => ok_path,
                Err(_) => {
                    return Ok(quick_error_output(
                        start,
                        &format!(
                            "[blocked by --root: cwd '{raw}' escapes allowed root '{}']",
                            r.display()
                        ),
                        1,
                    ));
                }
            }
        }
        (None, _) => resolve_cwd(cwd)?,
    };
    if root_owned.is_some() && !resolved_cwd.is_dir() {
        return Ok(quick_error_output(
            start,
            &format!("cwd is not an existing directory: {}", resolved_cwd.display()),
            1,
        ));
    }

    validate_shell_complexity(cmd).map_err(anyhow::Error::msg)?;
    let rewrite_table = RewriteTable::default();
    // #172: deno_task_shell has no heredoc grammar, so `<<EOF` bodies and `<<<word`
    // herestrings are lifted into the rewrite table before any other pass sees them.
    let heredoc_cmd = extract_heredocs(cmd, &rewrite_table).map_err(anyhow::Error::msg)?;
    let normalized_cmd = preprocess_command_cow(&heredoc_cmd);
    let multi_cmd = preprocess_multiple_redirects(&normalized_cmd, &rewrite_table)
        .map_err(anyhow::Error::msg)?;
    let param_cmd = preprocess_param_expansions(&multi_cmd).map_err(anyhow::Error::msg)?;
    let arith_cmd = preprocess_arithmetic(&param_cmd).map_err(anyhow::Error::msg)?;
    let mut list =
        parser::parse(&arith_cmd).map_err(|e| anyhow::Error::msg(format_shell_parse_error(e)))?;

    let mut ast_info = AstWalkInfo::default();
    if let Some(extra) = extra_env {
        ast_info.extra_env_upper = extra
            .keys()
            .map(|k| k.to_string_lossy().to_ascii_uppercase())
            .collect();
    }
    if let Err(msg) = collect_ast_commands(
        &list,
        &resolved_cwd,
        root_owned.as_deref(),
        &rewrite_table,
        &mut ast_info,
    ) {
        return Ok(quick_error_output(start, &msg, 1));
    }
    let allowed_read_files = Arc::new(allowed_read_files);
    let mut stdin = stdin;
    if extra_env.is_none_or(|env| env.is_empty()) {
        if let Some(out) = try_direct_builtin(
            &list,
            &resolved_cwd,
            root_owned.as_deref(),
            &allowed_read_files,
            ephemeral_direct,
            start,
            timeout_ms,
            cancel.as_ref(),
            &mut stdin,
        )
        .await?
        {
            return Ok(out);
        }
        if let Some(simple) = literal_simple_command(&list) {
            if let Some(out) = try_direct_external(
                &simple,
                &resolved_cwd,
                root_owned.as_deref(),
                ephemeral_direct,
                start,
                timeout_ms,
                cancel.as_ref(),
                &mut stdin,
            )
            .await?
            {
                return Ok(out);
            }
        }
    }
    uppercase_var_names(&mut list);
    let has_async = sequential_list_has_async(&list);
    if has_async {
        rewrite_top_level_exit(&mut list);
    }
    // Under --root, unquoted `$VAR` / `$(...)` words go through WordExec so
    // their glob expansion is root-checked (deno's own globbing is not).
    rewrite_shell_words_into(&mut list, &rewrite_table, root_owned.is_some());
    rewrite_dynamic_commands(&mut list);
    if has_async {
        append_fg_done_sentinel(&mut list);
    }

    let stats = Arc::new(ExecStats::default());
    if ast_info.has_builtin {
        stats.used_builtin.store(true, Ordering::Relaxed);
    }
    if !ast_info.externals.is_empty() {
        stats.used_external.store(true, Ordering::Relaxed);
    }

    let abort_event = runner_win::create_manual_reset_event().ok().map(Arc::new);

    let mut env_vars = runner_win::cached_process_env();
    if std::env::var_os("FASTSH_NO_BUILTIN").is_some() {
        sync_live_env_var(&mut env_vars, "FASTSH_NO_BUILTIN");
    }
    sync_live_env_var(&mut env_vars, "FASTSH_FALLBACK_ENCODING");
    if let Some(extra) = extra_env {
        for (k, v) in extra {
            let stale_key = env_vars
                .keys()
                .find(|existing| {
                    existing
                        .to_string_lossy()
                        .eq_ignore_ascii_case(&k.to_string_lossy())
                })
                .cloned();
            if let Some(sk) = stale_key {
                env_vars.remove(&sk);
            }
            env_vars.insert(k.clone(), v.clone());
        }
    }
    let handle = tokio::runtime::Handle::current();
    let stats_for_thread = stats.clone();
    let deadline = timeout_ms.map(|ms| Instant::now() + Duration::from_millis(ms));
    let output_redirects = ast_info.output_redirects.clone();
    let has_dynamic_output_redirect = ast_info.has_dynamic_output_redirect;
    let cache_tree_root = root_owned.clone().unwrap_or_else(|| resolved_cwd.clone());
    // Pre-evict output redirect targets so chained reads in the same command
    // (e.g. `echo new > f && rg new .`) cannot read stale cached bytes.
    for p in &output_redirects {
        workspace_cache::global().invalidate_file_mutation(p, true);
    }
    if has_dynamic_output_redirect {
        workspace_cache::global().invalidate_tree(&cache_tree_root);
    }

    let ctx = ExecCtx {
        stats: stats_for_thread.clone(),
        root: root_owned,
        abort_event: abort_event.clone(),
        allowed_read_files,
    };
    ctx.record_fallback_from_env(&env_vars);
    let ctx_for_decode = ctx.clone();

    let abort_event_outer = abort_event.clone();
    let stats_outer = stats.clone();
    let cancel_outer = cancel.clone();
    // Bytes the OUTER capture dropped beyond the cap: reported once on stderr below.
    let capture_dropped = Arc::new([AtomicU64::new(0), AtomicU64::new(0)]);
    let capture_dropped_inner = Arc::clone(&capture_dropped);
    let mut exec_handle =
        tokio::task::spawn_blocking(move || -> anyhow::Result<(i32, Vec<u8>, Vec<u8>)> {
            let local = tokio::task::LocalSet::new();
            handle.block_on(local.run_until(async move {
                let mut custom_commands =
                    build_custom_commands(&ctx, &ast_info, deadline, &rewrite_table);
                let fg_tracker = if has_async {
                    let tracker = Arc::new(FgAsyncTracker::new());
                    custom_commands.insert(
                        FG_DONE_INTERNAL.to_string(),
                        Rc::new(FgDoneCommand {
                            tracker: tracker.clone(),
                        }),
                    );
                    custom_commands.insert(
                        FG_EXIT_INTERNAL.to_string(),
                        Rc::new(FgExitCommand {
                            tracker: tracker.clone(),
                        }),
                    );
                    Some(tracker)
                } else {
                    None
                };
                let kill_signal = KillSignal::default();
                let state = ShellState::new(
                    env_vars,
                    resolved_cwd,
                    custom_commands,
                    kill_signal.clone(),
                );

                let stdin = stdin.unwrap_or_else(null_stdin_reader);
                let (stdout_r, stdout_w) = pipe();
                let (stderr_r, stderr_w) = pipe();

                let stdout_handle =
                    pipe_to_capped_vec_handle(stdout_r, runner_win::MAX_PIPE_CAPTURE_BYTES);
                let stderr_handle =
                    pipe_to_capped_vec_handle(stderr_r, runner_win::MAX_PIPE_CAPTURE_BYTES);

                let user_timed_out = Arc::new(AtomicBool::new(false));
                let user_cancelled = Arc::new(AtomicBool::new(false));
                let bg_reaped = Arc::new(AtomicBool::new(false));
                let bg_grace_task = fg_tracker.as_ref().map(|tracker| {
                    let tracker = tracker.clone();
                    let stats_bg = stats_for_thread.clone();
                    let kill_bg = kill_signal.clone();
                    let ev_bg = abort_event.clone();
                    let uto = user_timed_out.clone();
                    let uc = user_cancelled.clone();
                    let reaped = bg_reaped.clone();
                    tokio::task::spawn_local(async move {
                        let grace_ms = tokio::select! {
                            _ = tracker.done_notify.notified() => BG_ASYNC_GRACE_MS,
                            _ = kill_bg.wait_aborted() => BG_ABORT_GRACE_MS,
                        };
                        tokio::time::sleep(Duration::from_millis(grace_ms)).await;
                        if uto.load(Ordering::SeqCst) || uc.load(Ordering::SeqCst) {
                            return;
                        }
                        reaped.store(true, Ordering::SeqCst);
                        stats_bg.abort_flag.store(true, Ordering::Relaxed);
                        if let Some(ref ev) = ev_bg {
                            runner_win::signal_event(ev);
                        }
                        kill_bg.send(SignalKind::SIGKILL);
                    })
                });

                let exec_fut = execute_with_pipes(list, state, stdin, stdout_w, stderr_w);
                let cancel_task = cancel.as_ref().map(|c| {
                    let c = c.clone();
                    let stats_c = stats_for_thread.clone();
                    let kill_c = kill_signal.clone();
                    let ev_c = abort_event.clone();
                    let uc = user_cancelled.clone();
                    tokio::task::spawn_local(async move {
                        c.cancelled().await;
                        uc.store(true, Ordering::SeqCst);
                        stats_c.abort_flag.store(true, Ordering::Relaxed);
                        if let Some(ref ev) = ev_c {
                            runner_win::signal_event(ev);
                        }
                        kill_c.send(SignalKind::SIGKILL);
                    })
                });

                let raw_exit_code = if let Some(ms) = timeout_ms {
                    let stats_timer = stats_for_thread.clone();
                    let kill_timer = kill_signal.clone();
                    let ev_timer = abort_event.clone();
                    let uto = user_timed_out.clone();
                    let timer_handle = tokio::task::spawn_local(async move {
                        tokio::time::sleep(Duration::from_millis(ms)).await;
                        uto.store(true, Ordering::SeqCst);
                        stats_timer.timed_out.store(true, Ordering::Relaxed);
                        stats_timer.abort_flag.store(true, Ordering::Relaxed);
                        if let Some(ref ev) = ev_timer {
                            runner_win::signal_event(ev);
                        }
                        kill_timer.send(SignalKind::SIGKILL);
                    });
                    let code = match tokio::time::timeout(
                        Duration::from_millis(ms.saturating_add(200)),
                        exec_fut,
                    )
                    .await
                    {
                        Ok(code) => code,
                        Err(_) => {
                            user_timed_out.store(true, Ordering::SeqCst);
                            stats_for_thread.timed_out.store(true, Ordering::Relaxed);
                            stats_for_thread.abort_flag.store(true, Ordering::Relaxed);
                            if let Some(ref ev) = abort_event {
                                runner_win::signal_event(ev);
                            }
                            kill_signal.send(SignalKind::SIGKILL);
                            124
                        }
                    };
                    timer_handle.abort();
                    code
                } else if let Some(ref c) = cancel {
                    tokio::pin!(exec_fut);
                    tokio::select! {
                        code = &mut exec_fut => code,
                        _ = c.cancelled() => {
                            user_cancelled.store(true, Ordering::SeqCst);
                            stats_for_thread.abort_flag.store(true, Ordering::Relaxed);
                            if let Some(ref ev) = abort_event {
                                runner_win::signal_event(ev);
                            }
                            kill_signal.send(SignalKind::SIGKILL);
                            match tokio::time::timeout(Duration::from_millis(120), exec_fut).await {
                                Ok(_) | Err(_) => 124,
                            }
                        }
                    }
                } else {
                    exec_fut.await
                };
                if let Some(bt) = bg_grace_task {
                    bt.abort();
                }
                if let Some(ct) = cancel_task {
                    ct.abort();
                }

                let is_user_timeout = user_timed_out.load(Ordering::SeqCst);
                let is_user_cancel = user_cancelled.load(Ordering::SeqCst);
                let reaped_async =
                    bg_reaped.load(Ordering::SeqCst) && !is_user_timeout && !is_user_cancel;
                let exit_code = if reaped_async {
                    stats_for_thread.timed_out.store(false, Ordering::Relaxed);
                    stats_for_thread.abort_flag.store(false, Ordering::Relaxed);
                    if stats_for_thread.reaped_helpers.load(Ordering::Relaxed) == 0 {
                        stats_for_thread.reaped_helpers.store(1, Ordering::Relaxed);
                    }
                    let mut meta = stats_for_thread.meta.lock();
                    if meta.hint.is_none() {
                        meta.hint = Some(BG_SESSION_HINT.to_string());
                    }
                    match fg_tracker.as_ref() {
                        Some(t) if t.done_recorded.load(Ordering::SeqCst) => {
                            t.exit_code.load(Ordering::SeqCst)
                        }
                        _ => raw_exit_code,
                    }
                } else if is_user_timeout
                    || is_user_cancel
                    || stats_for_thread.timed_out.load(Ordering::Relaxed)
                    || stats_for_thread.abort_flag.load(Ordering::Relaxed)
                {
                    124
                } else {
                    raw_exit_code
                };

                let aborted = !reaped_async
                    && (is_user_timeout
                        || is_user_cancel
                        || stats_for_thread.timed_out.load(Ordering::Relaxed)
                        || stats_for_thread.abort_flag.load(Ordering::Relaxed));
                let (stdout, stderr) = if aborted {
                    let mut stdout_handle = stdout_handle;
                    let mut stderr_handle = stderr_handle;
                    let out_b =
                        match tokio::time::timeout(Duration::from_millis(60), &mut stdout_handle)
                            .await
                        {
                            Ok(res) => res.unwrap_or_default(),
                            Err(_) => {
                                stdout_handle.abort();
                                (Vec::new(), 0)
                            }
                        };
                    let err_b =
                        match tokio::time::timeout(Duration::from_millis(60), &mut stderr_handle)
                            .await
                        {
                            Ok(res) => res.unwrap_or_default(),
                            Err(_) => {
                                stderr_handle.abort();
                                (Vec::new(), 0)
                            }
                        };
                    (out_b, err_b)
                } else {
                    (
                        stdout_handle.await.unwrap_or_default(),
                        stderr_handle.await.unwrap_or_default(),
                    )
                };
                let ((stdout, dropped_out), (stderr, dropped_err)) = (stdout, stderr);
                capture_dropped_inner[0].store(dropped_out, Ordering::Relaxed);
                capture_dropped_inner[1].store(dropped_err, Ordering::Relaxed);
                Ok((exit_code, stdout, stderr))
            }))
        });

    let (exit_code, stdout_bytes, stderr_bytes, watchdog_timed_out) = if timeout_ms.is_none()
        && cancel_outer.is_none()
    {
        let (code, out, err) = exec_handle.await??;
        (code, out, err, None)
    } else {
        type ExecJoinResult =
            Result<anyhow::Result<(i32, Vec<u8>, Vec<u8>)>, tokio::task::JoinError>;
        enum RaceOutcome {
            Done(ExecJoinResult),
            Cancelled,
            TimedOut,
        }
        let cancel_fut = async {
            match cancel_outer.as_ref() {
                Some(c) => c.cancelled().await,
                None => std::future::pending::<()>().await,
            }
        };
        let timeout_fut = async {
            match timeout_ms {
                // Grace exceeds inner timeout + pipe drain + BG_ASYNC_GRACE_MS so
                // normal timeouts complete inside LocalSet with partial output intact.
                Some(ms) => {
                    tokio::time::sleep(Duration::from_millis(ms.saturating_add(WATCHDOG_GRACE_MS)))
                        .await
                }
                None => std::future::pending::<()>().await,
            }
        };
        let outcome = tokio::select! {
            biased;
            res = &mut exec_handle => RaceOutcome::Done(res),
            _ = cancel_fut => RaceOutcome::Cancelled,
            _ = timeout_fut => RaceOutcome::TimedOut,
        };
        let fire_watchdog = |exec_handle, timed_out: bool| {
            if timed_out {
                stats_outer.timed_out.store(true, Ordering::Release);
            }
            stats_outer.abort_flag.store(true, Ordering::Release);
            if let Some(ref ev) = abort_event_outer {
                runner_win::signal_event(ev);
            }
            stats_outer.meta.lock().hint = Some(WATCHDOG_HINT.to_string());
            drop(exec_handle);
            (
                124,
                Vec::new(),
                WATCHDOG_STDERR_MARKER.as_bytes().to_vec(),
                Some(timed_out),
            )
        };
        match outcome {
            RaceOutcome::Done(res) => {
                let (code, out, err) = res??;
                (code, out, err, None)
            }
            RaceOutcome::Cancelled => {
                match tokio::time::timeout(
                    Duration::from_millis(WATCHDOG_GRACE_MS),
                    &mut exec_handle,
                )
                .await
                {
                    Ok(res) => {
                        let (code, out, err) = res??;
                        (code, out, err, None)
                    }
                    Err(_) => fire_watchdog(exec_handle, false),
                }
            }
            RaceOutcome::TimedOut => fire_watchdog(exec_handle, true),
        }
    };

    let final_pref = ctx_for_decode.fallback_preference();
    let (dec_out, raw_stdout_bytes) =
        decode_top_level_stdout(stdout_bytes, final_pref, ephemeral_direct);
    let dec_err = crate::encoding::decode_vec_smart(stderr_bytes, final_pref, true);
    ctx_for_decode.record_lossy_replacements(dec_out.invalid_sequences + dec_err.invalid_sequences);
    let stdout = dec_out.text;
    let mut stderr = dec_err.text;
    append_capture_truncation_notice(
        &mut stderr,
        capture_dropped[0].load(Ordering::Relaxed),
        capture_dropped[1].load(Ordering::Relaxed),
    );
    crate::encoding::append_lossy_encoding_warning(
        &mut stderr,
        stats.lossy_replacements.load(Ordering::Relaxed),
    );

    // Post-execution cache invalidation for shell output redirects (`>` / `>>`).
    for p in &output_redirects {
        workspace_cache::global().invalidate_file_mutation(p, true);
    }
    if has_dynamic_output_redirect {
        workspace_cache::global().invalidate_tree(&cache_tree_root);
    }

    let exit_code = if exit_code == 0 && stats.arith_failed.load(Ordering::Relaxed) {
        1
    } else {
        exit_code
    };
    let elapsed = start.elapsed();
    let elapsed_ms = elapsed.as_millis();
    let elapsed_us = elapsed.as_micros();
    let (web_tag, hint, source_ref) = {
        let meta = stats.meta.lock();
        (meta.web_tag.clone(), meta.hint.clone(), meta.source_ref.clone())
    };
    Ok(RunOutput {
        stdout,
        raw_stdout_bytes,
        stderr,
        exit_code,
        elapsed_ms,
        elapsed_us,
        used_builtin: stats.used_builtin.load(Ordering::Relaxed),
        used_external: stats.used_external.load(Ordering::Relaxed),
        reaped_helpers: stats.reaped_helpers.load(Ordering::Relaxed),
        timed_out: watchdog_timed_out.unwrap_or_else(|| stats.timed_out.load(Ordering::Relaxed)),
        web_tag,
        hint,
        source_ref,
        web_raw_bytes: stats.web_raw_bytes.load(Ordering::Relaxed),
        web_hits: stats.web_hits.load(Ordering::Relaxed),
        web_cached_hits: stats.web_cached_hits.load(Ordering::Relaxed),
    })
}

fn sync_live_env_var(env_vars: &mut HashMap<OsString, OsString>, name: &str) {
    let stale_key = env_vars
        .keys()
        .find(|existing| existing.to_string_lossy().eq_ignore_ascii_case(name))
        .cloned();
    if let Some(sk) = stale_key {
        env_vars.remove(&sk);
    }
    if let Some(live_val) = std::env::var_os(name) {
        env_vars.insert(OsString::from(name), live_val);
    }
}

/// Bounded capture writer mirroring `runner_win::PipeSink::capped`: retains the
/// first `cap` bytes and silently discards the rest, always reporting full
/// consumption so `pipe_to` keeps draining the OS pipe to EOF (no writer
/// deadlock, no spurious `BrokenPipe`). `dropped` counts every byte that was
/// not delivered, including a UTF-8 tail trimmed in text mode.
struct CappedWriter {
    buf: Vec<u8>,
    cap: usize,
    dropped: u64,
    /// Raw mode keeps the exact byte prefix (no UTF-8 tail trim): nested
    /// subcommand output may be binary, and the caller decides how to decode.
    raw_mode: bool,
}

impl CappedWriter {
    fn new(cap: usize) -> Self {
        Self::with_mode(cap, false)
    }

    fn with_mode(cap: usize, raw_mode: bool) -> Self {
        Self {
            buf: Vec::new(),
            cap,
            dropped: 0,
            raw_mode,
        }
    }

    fn dropped_bytes(&self) -> u64 {
        self.dropped
    }

    #[cfg(test)]
    fn into_vec(self) -> Vec<u8> {
        self.into_vec_with_dropped().0
    }

    fn into_vec_with_dropped(mut self) -> (Vec<u8>, u64) {
        if self.dropped_bytes() > 0 && !self.raw_mode {
            let before = self.buf.len();
            runner_win::trim_truncated_utf8_tail(&mut self.buf);
            self.dropped += (before - self.buf.len()) as u64;
        }
        let dropped = self.dropped_bytes();
        (self.buf, dropped)
    }
}

impl std::io::Write for CappedWriter {
    fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
        let take = if self.buf.len() < self.cap {
            data.len().min(self.cap - self.buf.len())
        } else {
            0
        };
        self.dropped += (data.len() - take) as u64;
        self.buf.extend_from_slice(&data[..take]);
        Ok(data.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// Drains `reader` into a capped buffer off the async runtime; yields the bytes
/// and how many were dropped beyond `cap`.
fn pipe_to_capped_vec_handle(
    reader: ShellPipeReader,
    cap: usize,
) -> tokio::task::JoinHandle<(Vec<u8>, u64)> {
    tokio::task::spawn_blocking(move || {
        let mut writer = CappedWriter::new(cap);
        let _ = reader.pipe_to(&mut writer);
        writer.into_vec_with_dropped()
    })
}

/// Appends ONE truncation notice for the outermost capture boundary (the
/// `RunOutput` the caller sees). Nested captures report their counts through
/// [`SubcommandOutput`] instead, so a notice is never printed twice and never
/// lands inside a stream an inner `2>/dev/null` discards.
pub(crate) fn append_capture_truncation_notice(
    stderr: &mut String,
    dropped_stdout: u64,
    dropped_stderr: u64,
) {
    if dropped_stdout == 0 && dropped_stderr == 0 {
        return;
    }
    if !stderr.is_empty() && !stderr.ends_with('\n') {
        stderr.push('\n');
    }
    let cap_mib = runner_win::MAX_PIPE_CAPTURE_BYTES / (1024 * 1024);
    let mut parts = Vec::with_capacity(2);
    if dropped_stdout > 0 {
        parts.push(format!("{dropped_stdout} stdout byte(s)"));
    }
    if dropped_stderr > 0 {
        parts.push(format!("{dropped_stderr} stderr byte(s)"));
    }
    stderr.push_str(&format!(
        "[fastsh: output exceeded the {cap_mib} MiB capture cap; dropped {}. Redirect to a file (`> out.txt`) to keep everything]\n",
        parts.join(" and ")
    ));
}

/// Decodes the stdout of the OUTERMOST capture. On CLI runs (`ephemeral`), the
/// original bytes are also kept whenever decoding could not be exact (binary
/// with NULs, or invalid sequences replaced with U+FFFD), so a non-terminal
/// stdout receives the program's real bytes, e.g. NUL-free `tail -c 100 bin`.
/// Cleanly decoded text (UTF-8, UTF-16 BOM, explicit or console code page)
/// keeps the transcoded UTF-8 text only.
fn decode_top_level_stdout(
    bytes: Vec<u8>,
    pref: crate::encoding::FallbackPreference,
    ephemeral: bool,
) -> (crate::encoding::DecodedText, Option<Vec<u8>>) {
    let explicit_utf16 = matches!(
        pref,
        crate::encoding::FallbackPreference::Explicit(enc)
            if crate::encoding::is_utf16_encoding(enc)
    );
    if !ephemeral || explicit_utf16 {
        return crate::encoding::decode_vec_smart_preserving_binary(bytes, pref, true, ephemeral);
    }
    match String::from_utf8(bytes) {
        Ok(text) => (
            crate::encoding::DecodedText {
                text,
                invalid_sequences: 0,
                is_binary: false,
            },
            None,
        ),
        Err(err) => {
            let raw = err.into_bytes();
            let dec = crate::encoding::decode_bytes_smart(&raw, pref, true);
            let keep = dec.is_binary || dec.invalid_sequences > 0;
            (dec, keep.then_some(raw))
        }
    }
}

/// Exit code plus raw captured bytes of one subcommand (`xargs`, `find -exec`,
/// `env`, `time`, ... and the direct fast path). Bytes are exactly what the
/// command wrote, minus anything beyond the capture cap (counted in
/// `truncated_*_bytes`); nothing here is decoded or re-encoded.
#[derive(Debug, Clone, Default)]
pub(crate) struct SubcommandOutput {
    pub exit_code: i32,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
    pub truncated_stdout_bytes: u64,
    pub truncated_stderr_bytes: u64,
    /// `true` when an external executable ran (resolution failures included).
    pub external: bool,
}

/// Raw result parked by [`run_with_captured_pipes`] when a raw dispatch asked for it.
struct RawCapture {
    code: i32,
    stdout: Vec<u8>,
    stderr: Vec<u8>,
    dropped_stdout: u64,
    dropped_stderr: u64,
}

thread_local! {
    /// Raw-capture seam: set by [`dispatch_subcommand_inner`] right before it
    /// calls a direct-dispatch function. The FIRST `run_with_captured_pipes` on
    /// this thread consumes it (before its closure runs, so nested dispatches
    /// inside the closure never see it) and parks its undecoded bytes in
    /// `RAW_CAPTURE_OUT` instead of round-tripping them through `String`.
    /// Dispatch functions that build `String` output directly never consume it
    /// and are returned as text.
    static RAW_CAPTURE_REQUEST: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    static RAW_CAPTURE_OUT: std::cell::RefCell<Option<RawCapture>> =
        const { std::cell::RefCell::new(None) };
}

fn null_stdin_reader() -> ShellPipeReader {
    match File::open("NUL") {
        Ok(f) => ShellPipeReader::from_std(f),
        Err(_) => {
            let (r, w) = pipe();
            drop(w);
            r
        }
    }
}

/// Runs `f` with capped stdout/stderr capture pipes on the calling thread.
/// Returns `(code, stdout, stderr, dropped_stdout, dropped_stderr)`.
fn capture_pipes<F>(
    stdin_opt: Option<ShellPipeReader>,
    raw_mode: bool,
    f: F,
) -> (i32, Vec<u8>, Vec<u8>, u64, u64)
where
    F: FnOnce(ShellPipeReader, &mut ShellPipeWriter, &mut ShellPipeWriter) -> i32,
{
    let stdin = stdin_opt.unwrap_or_else(null_stdin_reader);
    let (out_r, mut out_w) = pipe();
    let (err_r, mut err_w) = pipe();

    std::thread::scope(|s| {
        let t_out = s.spawn(move || {
            let mut writer = CappedWriter::with_mode(runner_win::MAX_PIPE_CAPTURE_BYTES, raw_mode);
            let _ = out_r.pipe_to(&mut writer);
            writer.into_vec_with_dropped()
        });
        let t_err = s.spawn(move || {
            let mut writer = CappedWriter::with_mode(runner_win::MAX_PIPE_CAPTURE_BYTES, raw_mode);
            let _ = err_r.pipe_to(&mut writer);
            writer.into_vec_with_dropped()
        });
        let code = f(stdin, &mut out_w, &mut err_w);
        drop(out_w);
        drop(err_w);
        let (out_bytes, d_out) = t_out.join().unwrap_or_default();
        let (err_bytes, d_err) = t_err.join().unwrap_or_default();
        (code, out_bytes, err_bytes, d_out, d_err)
    })
}

/// Raw variant of [`run_with_captured_pipes`]: never decodes and never touches
/// `ExecMeta::raw_stdout_bytes` (only the outermost boundary may set that).
fn run_with_captured_pipes_raw<F>(
    stdin_opt: Option<ShellPipeReader>,
    f: F,
) -> (i32, Vec<u8>, Vec<u8>, u64, u64)
where
    F: FnOnce(ShellPipeReader, &mut ShellPipeWriter, &mut ShellPipeWriter) -> i32,
{
    capture_pipes(stdin_opt, true, f)
}

fn run_with_captured_pipes<F>(
    ctx: &ExecCtx,
    stdin_opt: Option<ShellPipeReader>,
    f: F,
) -> (i32, String, String)
where
    F: FnOnce(ShellPipeReader, &mut ShellPipeWriter, &mut ShellPipeWriter) -> i32,
{
    if RAW_CAPTURE_REQUEST.with(|r| r.replace(false)) {
        let (code, stdout, stderr, dropped_stdout, dropped_stderr) =
            run_with_captured_pipes_raw(stdin_opt, f);
        RAW_CAPTURE_OUT.with(|slot| {
            *slot.borrow_mut() = Some(RawCapture {
                code,
                stdout,
                stderr,
                dropped_stdout,
                dropped_stderr,
            });
        });
        return (code, String::new(), String::new());
    }
    // Text fallback for a caller outside the dispatch seam: decode only.
    let (code, out_bytes, err_bytes, _, _) = capture_pipes(stdin_opt, false, f);
    let pref = ctx.fallback_preference();
    let dec_out = crate::encoding::decode_vec_smart(out_bytes, pref, true);
    let dec_err = crate::encoding::decode_vec_smart(err_bytes, pref, true);
    ctx.record_lossy_replacements(dec_out.invalid_sequences + dec_err.invalid_sequences);
    (code, dec_out.text, dec_err.text)
}

fn block_on_tokio_future<F: std::future::Future>(fut: F) -> F::Output {
    if let Ok(handle) = tokio::runtime::Handle::try_current() {
        handle.block_on(fut)
    } else {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("create fallback tokio runtime")
            .block_on(fut)
    }
}

/// What [`dispatch_subcommand_inner`] produced: built-ins that assemble a
/// `String` themselves stay text; pipe-capturing built-ins and externals are raw.
enum DispatchCapture {
    Text {
        code: i32,
        stdout: String,
        stderr: String,
    },
    Raw(SubcommandOutput),
}

fn fallback_reason_note(lower: &str, why: &str) -> String {
    format!("[fastsh: {lower}: {why}]\n")
}

fn dispatch_subcommand_inner(
    cmd_name: &str,
    args: &[String],
    cwd: &Path,
    env: &HashMap<OsString, OsString>,
    ctx: &ExecCtx,
    stdin_opt: Option<ShellPipeReader>,
) -> DispatchCapture {
    let lower = cmd_name.to_ascii_lowercase();
    if let Some(spec) = BUILTIN_REGISTRY.iter().find(|b| b.name == lower) {
        if !is_builtin_opted_out_env(spec, Some(env), ctx.root.is_some()) {
            if let Some(dispatch) = spec.direct_dispatch {
                // One PATH probe, only for an invocation the built-in would reject.
                let probe = check_unsupported_flag_for_fallback(&lower, args)
                    .map(|_| resolve_safe_external_fallback(&lower, cwd, env, ctx));
                if !matches!(probe, Some(Ok(_))) {
                    let note = match probe {
                        Some(Err(why)) => fallback_reason_note(&lower, why),
                        _ => String::new(),
                    };
                    let prev_req = RAW_CAPTURE_REQUEST.with(|r| r.replace(true));
                    let prev_out = RAW_CAPTURE_OUT.with(|s| s.borrow_mut().take());
                    let (code, stdout, mut stderr) =
                        dispatch(&lower, args, cwd, env, ctx, stdin_opt);
                    RAW_CAPTURE_REQUEST.with(|r| r.set(prev_req));
                    let raw =
                        RAW_CAPTURE_OUT.with(|s| std::mem::replace(&mut *s.borrow_mut(), prev_out));
                    return match raw {
                        Some(rc) => {
                            let mut err_bytes = rc.stderr;
                            err_bytes.extend_from_slice(note.as_bytes());
                            DispatchCapture::Raw(SubcommandOutput {
                                exit_code: rc.code,
                                stdout: rc.stdout,
                                stderr: err_bytes,
                                truncated_stdout_bytes: rc.dropped_stdout,
                                truncated_stderr_bytes: rc.dropped_stderr,
                                external: false,
                            })
                        }
                        None => {
                            stderr.push_str(&note);
                            DispatchCapture::Text {
                                code,
                                stdout,
                                stderr,
                            }
                        }
                    };
                }
            }
        }
    }

    let exe = match runner_win::resolve_executable(OsStr::new(cmd_name), cwd, env) {
        Ok(p) => p,
        Err(msg) => {
            return DispatchCapture::Raw(SubcommandOutput {
                exit_code: if msg.contains("command not found") {
                    127
                } else {
                    1
                },
                stderr: format!("{msg}\n").into_bytes(),
                external: true,
                ..SubcommandOutput::default()
            });
        }
    };
    let os_args: Vec<OsString> = args.iter().map(OsString::from).collect();
    let ext_stdin = stdin_opt.map(PipeReadAdapter);
    let res = runner_win::run_external(
        &exe,
        &os_args,
        cwd,
        env,
        ext_stdin,
        None,
        &ctx.stats.abort_flag,
        ctx.abort_event.as_deref(),
    );
    if !is_readonly_external(cmd_name, &os_args) {
        workspace_cache::global().invalidate_tree(ctx.root.as_deref().unwrap_or(cwd));
    }
    DispatchCapture::Raw(match res {
        Ok(ext) => SubcommandOutput {
            exit_code: ext.exit_code,
            stdout: ext.stdout,
            stderr: ext.stderr,
            truncated_stdout_bytes: ext.truncated_stdout_bytes,
            truncated_stderr_bytes: ext.truncated_stderr_bytes,
            external: true,
        },
        Err(msg) => SubcommandOutput {
            exit_code: 1,
            stderr: format!("{msg}\n").into_bytes(),
            external: true,
            ..SubcommandOutput::default()
        },
    })
}

/// Shared subcommand dispatcher for `xargs`, `env`, `time`, and `find -exec`:
/// returns the subcommand's exact bytes (built-in or external) with capture
/// truncation counts, never decoding mid-pipeline.
// Consumed by the `xargs`/`env`/`time`/`find -exec` builtins (sibling track).
#[allow(dead_code)]
pub(crate) fn dispatch_subcommand_raw(
    cmd_name: &str,
    args: &[String],
    cwd: &Path,
    env: &HashMap<OsString, OsString>,
    ctx: &ExecCtx,
    stdin_opt: Option<ShellPipeReader>,
) -> SubcommandOutput {
    match dispatch_subcommand_inner(cmd_name, args, cwd, env, ctx, stdin_opt) {
        DispatchCapture::Raw(out) => out,
        DispatchCapture::Text {
            code,
            stdout,
            stderr,
        } => SubcommandOutput {
            exit_code: code,
            stdout: stdout.into_bytes(),
            stderr: stderr.into_bytes(),
            ..SubcommandOutput::default()
        },
    }
}

fn subcommand_fallback_pref(
    out: &SubcommandOutput,
    env: &HashMap<OsString, OsString>,
    ctx: &ExecCtx,
) -> crate::encoding::FallbackPreference {
    if out.external {
        crate::encoding::fallback_preference_from_env_map(Some(env))
    } else {
        ctx.fallback_preference()
    }
}


/// Outermost-boundary variant used by the direct built-in fast path: keeps
/// raw stdout for CLI non-terminal output and appends the single capture
/// truncation notice.
fn dispatch_subcommand_top(
    cmd_name: &str,
    args: &[String],
    cwd: &Path,
    env: &HashMap<OsString, OsString>,
    ctx: &ExecCtx,
    stdin_opt: Option<ShellPipeReader>,
) -> (i32, String, String, bool) {
    match dispatch_subcommand_inner(cmd_name, args, cwd, env, ctx, stdin_opt) {
        DispatchCapture::Text {
            code,
            stdout,
            stderr,
        } => (code, stdout, stderr, false),
        DispatchCapture::Raw(out) => {
            let pref = subcommand_fallback_pref(&out, env, ctx);
            let (dec_out, raw_bin) = decode_top_level_stdout(out.stdout, pref, ctx.stats.ephemeral);
            ctx.stats.meta.lock().raw_stdout_bytes = raw_bin;
            let dec_err = crate::encoding::decode_vec_smart(out.stderr, pref, true);
            ctx.record_lossy_replacements(dec_out.invalid_sequences + dec_err.invalid_sequences);
            let mut stderr = dec_err.text;
            append_capture_truncation_notice(
                &mut stderr,
                out.truncated_stdout_bytes,
                out.truncated_stderr_bytes,
            );
            (out.exit_code, dec_out.text, stderr, out.external)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write as _;

    fn capped_bytes(cap: usize, chunks: &[&[u8]]) -> (Vec<u8>, Vec<usize>) {
        let mut writer = CappedWriter::new(cap);
        let mut written = Vec::new();
        for chunk in chunks {
            written.push(writer.write(chunk).unwrap());
        }
        (writer.into_vec(), written)
    }

    #[test]
    fn capped_writer_exact_cap_and_bytes_intact() {
        let (bytes, written) = capped_bytes(8, &[b"1234", b"5678"]);
        assert_eq!(bytes.as_slice(), b"12345678");
        assert_eq!(written, [4, 4]);

        let (bytes, _) = capped_bytes(16, &["héllo".as_bytes()]);
        assert_eq!(bytes.as_slice(), "héllo".as_bytes());
    }

    #[test]
    fn capped_writer_discards_excess_but_always_reports_full_consumption() {
        let (bytes, written) = capped_bytes(8, &[b"1234567890ab", b"cd", b"ef"]);
        assert_eq!(bytes.as_slice(), b"12345678");
        assert_eq!(written, [12, 2, 2]);

        let (bytes, written) = capped_bytes(0, &[b"abc"]);
        assert!(bytes.is_empty());
        assert_eq!(written, [3]);
    }

    #[test]
    fn capped_writer_trims_incomplete_utf8_tail_only_when_truncated() {
        let (bytes, _) = capped_bytes(3, &["a日".as_bytes()]);
        assert_eq!(bytes.as_slice(), b"a");
        let decoded = crate::encoding::decode_vec_smart(
            bytes,
            crate::encoding::FallbackPreference::Explicit(encoding_rs::SHIFT_JIS),
            true,
        );
        assert_eq!(decoded.text, "a");
        assert_eq!(decoded.invalid_sequences, 0);

        let (bytes, _) = capped_bytes(16, &[&[b'a', 0xE6, 0x97]]);
        assert_eq!(bytes.as_slice(), [b'a', 0xE6, 0x97].as_slice());

        let (bytes, _) = capped_bytes(2, &[&[0x8A, 0x6D, 0xFF]]);
        assert_eq!(bytes.as_slice(), [0x8A, 0x6D].as_slice());

        let (bytes, _) = capped_bytes(16, &[&[0xFF, b'a']]);
        assert_eq!(bytes.as_slice(), [0xFF, b'a'].as_slice());
    }

    fn plain_ctx(root: Option<PathBuf>) -> ExecCtx {
        ExecCtx {
            stats: Arc::new(ExecStats::default()),
            root,
            abort_event: None,
            allowed_read_files: Arc::new(Vec::new()),
        }
    }

    fn strings(xs: &[&str]) -> Vec<String> {
        xs.iter().map(|x| (*x).to_string()).collect()
    }

    fn wave1_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "fastsh_exec_w1_{tag}_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        canonicalize_clean(&dir).unwrap()
    }

    async fn run_in(cmd: &str, dir: &Path, root: Option<&Path>) -> RunOutput {
        let cwd = dir.to_string_lossy().into_owned();
        run_command_with_root(cmd, Some(&cwd), Some(20_000), root)
            .await
            .unwrap_or_else(|e| panic!("`{cmd}` failed to run: {e:#}"))
    }

    #[tokio::test]
    async fn heredoc_quoted_unquoted_tabs_and_multiple_per_line() {
        let dir = wave1_dir("hd");
        let r = run_in("cat <<'EOF'\n$HOME ${x} `y`\nEOF", &dir, None).await;
        assert_eq!(
            (r.exit_code, r.stdout.as_str()),
            (0, "$HOME ${x} `y`\n"),
            "{}",
            r.stderr
        );

        let r = run_in(
            "X=hi; cat <<EOF\n$X \\$X ${X}! $(echo b) `echo c` \"q\"\nEOF",
            &dir,
            None,
        )
        .await;
        assert_eq!(r.stdout, "hi $X hi! b c \"q\"\n", "stderr={}", r.stderr);

        let r = run_in("cat <<-EOF\n\t\tindented\n\tEOF", &dir, None).await;
        assert_eq!(r.stdout, "indented\n", "stderr={}", r.stderr);

        let r = run_in("cat <<A; cat <<B\none\nA\ntwo\nB", &dir, None).await;
        assert_eq!(r.stdout, "one\ntwo\n", "stderr={}", r.stderr);

        let r = run_in("cat <<EOF | tr a-z A-Z\nabc\nEOF", &dir, None).await;
        assert_eq!(r.stdout, "ABC\n", "stderr={}", r.stderr);

        // Only the last stdin redirect feeds the command.
        let r = run_in("cat <<A <<B\nfirst\nA\nsecond\nB", &dir, None).await;
        assert_eq!(r.stdout, "second\n", "stderr={}", r.stderr);

        // `<<` inside arithmetic or quotes is not a heredoc.
        let r = run_in("echo $((1 << 2)) '<<x'", &dir, None).await;
        assert_eq!(r.stdout.trim(), "4 <<x", "stderr={}", r.stderr);

        let r = run_in("cat <<EOF\r\nx\r\nEOF\r\n", &dir, None).await;
        assert_eq!(
            (r.exit_code, r.stdout.trim_end()),
            (0, "x"),
            "stderr={}",
            r.stderr
        );

        let err = run_command(
            "cat <<EOF\nno terminator",
            Some(&dir.to_string_lossy()),
            Some(5_000),
        )
        .await
        .unwrap_err()
        .to_string();
        assert!(err.contains("EOF"), "{err}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn heredoc_large_body_streams_without_deadlock() {
        let dir = wave1_dir("hdbig");
        let line = "a".repeat(99);
        let body: String = (0..3_000).map(|_| format!("{line}\n")).collect();
        let cmd = format!("cat <<'EOF' | wc -c\n{body}EOF");
        let r = run_in(&cmd, &dir, None).await;
        assert_eq!(r.stdout.trim(), "300000", "stderr={}", r.stderr);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn herestring_adds_newline_and_expands_without_splitting() {
        let dir = wave1_dir("hs");
        let r = run_in("cat <<<\"x  y\"", &dir, None).await;
        assert_eq!(r.stdout, "x  y\n", "stderr={}", r.stderr);
        let r = run_in("V='a  b'; cat <<< $V", &dir, None).await;
        assert_eq!(r.stdout, "a  b\n", "stderr={}", r.stderr);
        let r = run_in("tr a-z A-Z <<< hello", &dir, None).await;
        assert_eq!(r.stdout, "HELLO\n", "stderr={}", r.stderr);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn heredoc_and_herestring_expansions_stay_inside_root() {
        let outer = wave1_dir("hdroot");
        let inner = outer.join("inner");
        std::fs::create_dir_all(&inner).unwrap();
        std::fs::write(outer.join("secret.txt"), "TOPSECRET").unwrap();
        for cmd in [
            "cat <<EOF\n$(cat ../secret.txt)\nEOF",
            "cat <<< \"$(cat ../secret.txt)\"",
            "cat <<EOF\n`cat ../secret.txt`\nEOF",
        ] {
            let cwd = inner.to_string_lossy().into_owned();
            let res = run_command_with_root(cmd, Some(&cwd), Some(10_000), Some(&inner)).await;
            let leaked = match &res {
                Ok(r) => r.stdout.contains("TOPSECRET"),
                Err(_) => false,
            };
            assert!(!leaked, "`{cmd}` leaked outside --root: {res:?}");
        }
        // Quoted heredoc bodies are never executed, so they need no fence.
        let r = run_in(
            "cat <<'EOF'\n$(cat ../secret.txt)\nEOF",
            &inner,
            Some(&inner),
        )
        .await;
        assert_eq!(r.stdout, "$(cat ../secret.txt)\n", "stderr={}", r.stderr);
        let _ = std::fs::remove_dir_all(&outer);
    }

    #[tokio::test]
    async fn output_redirects_reject_directories_and_map_std_streams() {
        let dir = wave1_dir("redir");
        std::fs::create_dir_all(dir.join("sub")).unwrap();
        std::fs::write(dir.join("plain.txt"), "x").unwrap();

        let r = run_in("echo hi > sub", &dir, Some(&dir)).await;
        assert_eq!(r.exit_code, 1, "stdout={} stderr={}", r.stdout, r.stderr);
        assert!(r.stderr.contains("Is a directory"), "{}", r.stderr);

        let r = run_in("echo hi > newdir/", &dir, Some(&dir)).await;
        assert_ne!(r.exit_code, 0, "stderr={}", r.stderr);
        assert!(!dir.join("newdir").exists());

        let r = run_in("echo hi > plain.txt/", &dir, None).await;
        assert_ne!(r.exit_code, 0, "stderr={}", r.stderr);
        assert!(r.stderr.contains("Not a directory"), "{}", r.stderr);

        let r = run_in("echo hi > /dev/stderr", &dir, Some(&dir)).await;
        assert_eq!(
            (r.exit_code, r.stdout.as_str()),
            (0, ""),
            "stderr={}",
            r.stderr
        );
        assert!(r.stderr.contains("hi"), "{}", r.stderr);

        let r = run_in("echo hi 2> /dev/null > /dev/stdout", &dir, Some(&dir)).await;
        assert_eq!(r.stdout.trim(), "hi", "stderr={}", r.stderr);
        assert!(
            !dir.join("dev").exists(),
            "stream device must not create a file"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn input_redirect_admits_only_declared_file_dep_under_root() {
        let outer = wave1_dir("filedep");
        let inner = outer.join("inner");
        std::fs::create_dir_all(&inner).unwrap();
        let spill = outer.join("spill.txt");
        std::fs::write(&spill, "SPILLED").unwrap();
        std::fs::write(outer.join("secret.txt"), "TOPSECRET").unwrap();
        let spill_canon = canonicalize_clean(&spill).unwrap();
        let mut env = HashMap::new();
        env.insert(
            OsString::from("FILE_A"),
            spill_canon.clone().into_os_string(),
        );
        let cwd = inner.to_string_lossy().into_owned();
        let run = |cmd: &'static str, files: Vec<PathBuf>| {
            let env = env.clone();
            let cwd = cwd.clone();
            let inner = inner.clone();
            async move {
                run_command_with_root_env_and_files_cancel_opts(
                    cmd,
                    Some(&cwd),
                    Some(10_000),
                    Some(&inner),
                    Some(&env),
                    files,
                    None,
                    false,
                )
                .await
            }
        };
        // Quoted: %TEMP% spill paths can contain spaces (`C:\Users\Windows 11 Pro\...`).
        let r = run("cat < \"$FILE_A\"", vec![spill_canon.clone()])
            .await
            .unwrap();
        assert_eq!(
            (r.exit_code, r.stdout.as_str()),
            (0, "SPILLED"),
            "stderr={}",
            r.stderr
        );

        // Undeclared spill path, or a variable re-pointed at a secret: both blocked.
        let blocked = run("cat < \"$FILE_A\"", Vec::new()).await;
        assert!(
            blocked
                .as_ref()
                .map_or(true, |r| r.exit_code != 0 && !r.stdout.contains("SPILLED")),
            "{blocked:?}"
        );
        let hijack = run("FILE_A=../secret.txt; cat < \"$FILE_A\"", vec![spill_canon]).await;
        assert!(
            hijack
                .as_ref()
                .map_or(true, |r| !r.stdout.contains("TOPSECRET")),
            "{hijack:?}"
        );
        let _ = std::fs::remove_dir_all(&outer);
    }

    #[test]
    fn dispatch_subcommand_raw_keeps_binary_bytes_and_counts() {
        let dir = wave1_dir("rawdisp");
        let bytes: Vec<u8> = vec![0xFF, 0x00, b'a', 0x80, b'\r', b'\n', 0xFE];
        std::fs::write(dir.join("bin.dat"), &bytes).unwrap();
        let ctx = plain_ctx(None);
        let out = dispatch_subcommand_raw(
            "cat",
            &strings(&["bin.dat"]),
            &dir,
            &HashMap::new(),
            &ctx,
            None,
        );
        assert_eq!(out.exit_code, 0, "{}", String::from_utf8_lossy(&out.stderr));
        assert_eq!(out.stdout, bytes);
        assert_eq!(
            (out.truncated_stdout_bytes, out.truncated_stderr_bytes),
            (0, 0)
        );
        assert!(!out.external);

        let missing = dispatch_subcommand_raw(
            "cat",
            &strings(&["nope.dat"]),
            &dir,
            &HashMap::new(),
            &ctx,
            None,
        );
        assert_ne!(missing.exit_code, 0);
        assert!(!missing.stderr.is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn capped_writer_counts_dropped_bytes_in_raw_and_text_modes() {
        let mut raw = CappedWriter::with_mode(3, true);
        raw.write_all("a日b".as_bytes()).unwrap();
        let (buf, dropped) = raw.into_vec_with_dropped();
        assert_eq!(buf, [b'a', 0xE6, 0x97]);
        assert_eq!(dropped, 2);

        let mut text = CappedWriter::new(3);
        text.write_all("a日b".as_bytes()).unwrap();
        let (buf, dropped) = text.into_vec_with_dropped();
        assert_eq!(buf, b"a");
        assert_eq!(dropped, 4, "trimmed partial UTF-8 tail counts as dropped");

        let mut fits = CappedWriter::with_mode(8, true);
        fits.write_all(b"abc").unwrap();
        assert_eq!(fits.into_vec_with_dropped(), (b"abc".to_vec(), 0));
    }

    #[test]
    fn top_level_decode_keeps_raw_only_when_lossy() {
        use crate::encoding::FallbackPreference;
        let (text, raw) =
            decode_top_level_stdout(b"plain\n".to_vec(), FallbackPreference::Unset, true);
        assert_eq!((text.text.as_str(), raw), ("plain\n", None));

        let bin = vec![0xFF, 0x00, 0xFE, b'x'];
        let (_, raw) = decode_top_level_stdout(bin.clone(), FallbackPreference::Unset, true);
        assert_eq!(raw.as_deref(), Some(bin.as_slice()));
    }

    #[tokio::test]
    async fn cli_stdin_disabled_never_forwards_or_blocks() {
        assert!(forwarded_cli_stdin(CliStdinMode::Disabled).is_none());
        let dir = wave1_dir("clistdin");
        let r = run_cli_command_with_root_and_stdin(
            "cat",
            Some(&dir),
            None,
            Some(5_000),
            CliStdinMode::Disabled,
        )
        .await
        .unwrap();
        assert_eq!(
            (r.exit_code, r.stdout.as_str(), r.timed_out),
            (0, "", false)
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn truncation_notice_reports_counts_once() {
        let mut s = String::new();
        append_capture_truncation_notice(&mut s, 0, 0);
        assert!(s.is_empty());
        append_capture_truncation_notice(&mut s, 5, 7);
        assert!(
            s.contains("5 stdout byte(s)") && s.contains("7 stderr byte(s)"),
            "{s}"
        );
        assert_eq!(s.matches("capture cap").count(), 1, "{s}");
    }

    #[test]
    fn test_three_args_binary_operator_beats_leading_bang() {
        let ctx = plain_ctx(None);
        let cwd = std::env::temp_dir();
        let code = |args: &[&str], bracket: bool| run_test_sync(&strings(args), &cwd, &ctx, bracket).0;
        assert_eq!(code(&["!", "=", "!"], false), 0);
        assert_eq!(code(&["!", "==", "!"], false), 0);
        assert_eq!(code(&["!", "!=", "!"], false), 1);
        assert_eq!(code(&["!", "=", "!", "]"], true), 0);
        assert_eq!(code(&["!", "-eq", "1"], false), 2, "non-integer lhs is still an error");
        // Without a binary primary in the middle, `!` keeps negating a unary test.
        assert_eq!(code(&["!", "-z", "x"], false), 0);
        assert_eq!(code(&["!", "-n", "x"], false), 1);
        assert_eq!(code(&["a", "=", "b"], false), 1);
    }

    #[test]
    fn glob_root_check_keeps_leading_separator_and_drive() {
        let dir = std::env::temp_dir().join(format!("fastsh_glob_root_{}", std::process::id()));
        std::fs::create_dir_all(dir.join("sub")).unwrap();
        let root = canonicalize_clean(&dir).unwrap();
        for escaping in ["/*", "\\*", "/f*", "C:/*", "C:\\*", "../*", "sub/../../*", "sub/..\\x*"] {
            assert!(
                check_glob_pattern_within_root(escaping, &root, &root).is_err(),
                "{escaping} must be blocked under --root"
            );
        }
        for inside in ["*", "*.txt", "sub/*", "sub/*.rs", "./*", "s?b/*"] {
            assert!(
                check_glob_pattern_within_root(inside, &root, &root).is_ok(),
                "{inside} stays inside --root"
            );
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn glob_expansion_post_filters_matches_outside_root() {
        let dir = std::env::temp_dir().join(format!("fastsh_glob_filter_{}", std::process::id()));
        std::fs::create_dir_all(dir.join("in")).unwrap();
        std::fs::write(dir.join("in").join("a.txt"), b"a").unwrap();
        std::fs::write(dir.join("b.txt"), b"b").unwrap();
        let root = canonicalize_clean(&dir.join("in")).unwrap();
        let outer = canonicalize_clean(&dir).unwrap();
        let opts = ShellOptions::default();
        let hits = glob_expand_blocking("*.txt".to_string(), &root, opts, Some(&root)).unwrap();
        assert_eq!(hits, vec![OsString::from("a.txt")]);
        // The absolute pattern's static prefix is the parent dir: refused up front.
        let abs = format!("{}/*.txt", outer.display());
        assert!(glob_expand_blocking(abs.clone(), &root, opts, Some(&root)).is_err());
        // Without --root the same pattern still expands normally.
        let free = glob_expand_blocking(abs, &root, opts, None).unwrap();
        assert_eq!(free.len(), 1);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
