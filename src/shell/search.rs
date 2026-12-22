use std::collections::{HashMap, HashSet};
use std::ffi::OsString;
use std::fmt::Write as _;
use std::fs::{self, File};
use std::io::{self, Read};
#[cfg(windows)]
use std::os::windows::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use aho_corasick::AhoCorasick;
use deno_task_shell::{ExecuteResult, ShellCommand, ShellCommandContext, ShellPipeReader};
use futures::future::LocalBoxFuture;
use futures::FutureExt;
use grep_matcher::{Matcher, NoError};
use grep_regex::RegexMatcherBuilder;
use grep_searcher::{
    BinaryDetection, SearcherBuilder, Sink, SinkContext, SinkContextKind, SinkFinish, SinkMatch,
};
use ignore::overrides::{Override, OverrideBuilder};
use ignore::{WalkBuilder, WalkState};

use crate::args::{FlagSpec, ParseOptions, ParsedValue, PosixArgParser};
use crate::encoding::{
    fallback_encoding_from_env_map, file_needs_fallback, for_each_decoded_line,
    for_each_decoded_slice_line, probe_needs_fallback, resolve_encoding_mode, to_grep_encoding,
    EncodingMode, PipeReaderAdapter, FALLBACK_PROBE_BYTES,
};
use crate::workspace_cache::{
    self, CachedFileEntry, DirWatcher, SearchReadResult, TreeBuildGuard, TreeLookup,
};

use super::fence::{canonicalize_clean, is_null_device, ExecCtx, PathAccess};
use super::fs_ops::{arg_strings, format_path_display, stdin_is_connected, DisplayPrefix};
use super::ExecStats;

static ACTIVE_WALKS: AtomicUsize = AtomicUsize::new(0);

type CachedByteRecord = (PathBuf, u64, u128, Arc<Vec<u8>>);
type SharedCachedByteRecords = Arc<Mutex<Vec<CachedByteRecord>>>;
type BinaryProbeRecord = (PathBuf, u64, u128);
type SharedBinaryProbeRecords = Arc<Mutex<Vec<BinaryProbeRecord>>>;

struct WalkPermit;
impl WalkPermit {
    fn acquire() -> Self {
        ACTIVE_WALKS.fetch_add(1, Ordering::Relaxed);
        Self
    }
    fn threads(&self) -> usize {
        let cpus = std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(4);
        let active = ACTIVE_WALKS.load(Ordering::Relaxed).max(1);
        (cpus / active).clamp(1, 16)
    }
}
impl Drop for WalkPermit {
    fn drop(&mut self) {
        ACTIVE_WALKS.fetch_sub(1, Ordering::Relaxed);
    }
}

pub(super) fn is_default_noise_dir(name: &str) -> bool {
    matches!(
        name,
        "target" | "node_modules" | "__pycache__" | ".venv" | "venv" | ".mypy_cache" | ".pytest_cache"
    )
}

/// Checks whether any root or its ancestor directories contain `.git`, `.gitignore`, or `.ignore`.
/// Default noise-directory pruning no longer depends on this (it is applied whenever the
/// standard filters are on), so only tests still call it.
#[cfg_attr(not(test), allow(dead_code))]
pub(super) fn root_has_gitignore(roots: &[PathBuf]) -> bool {
    roots.iter().any(|r| {
        r.ancestors().any(|anc| {
            anc.join(".gitignore").is_file() || anc.join(".git").exists() || anc.join(".ignore").is_file()
        })
    })
}

/// True when an ignore file *above* `root` changes what an ignore-aware walk of `root`
/// returns. The directory watcher only covers `root` itself, so a cached tree could never
/// notice such a file being edited, added or removed: these walks always read the disk.
///
/// Mirrors the `ignore` crate's parent rules: an ancestor `.ignore` always applies, while the
/// `.gitignore` / `.git/info/exclude` chain stops at the first directory that holds `.git`,
/// counted from `root` itself upward (that directory's own files are still read).
fn ancestor_ignore_affects_root(root: &Path) -> bool {
    let mut git_chain_open = !root.join(".git").exists();
    for dir in root.ancestors().skip(1) {
        if dir.join(".ignore").is_file() {
            return true;
        }
        if git_chain_open {
            if dir.join(".gitignore").is_file()
                || dir.join(".git").join("info").join("exclude").is_file()
            {
                return true;
            }
            git_chain_open = !dir.join(".git").exists();
        }
    }
    false
}

fn emit_skipped_hint(stats: &ExecStats, skipped: usize, flag_hint: &str) {
    if skipped > 0 {
        stats.meta.lock().hint = Some(format!(
            "{skipped} hidden/ignored skipped (pass {flag_hint} for all)"
        ));
    }
}

fn build_walk(
    roots: &[PathBuf],
    standard_filters: bool,
    hidden: bool,
    no_ignore: bool,
    max_depth: Option<usize>,
    apply_default_noise: bool,
    threads: usize,
) -> WalkBuilder {
    let mut wb = WalkBuilder::new(&roots[0]);
    for r in roots.iter().skip(1) {
        wb.add(r);
    }
    wb.standard_filters(standard_filters)
        .require_git(false)
        .hidden(!hidden)
        .git_ignore(!no_ignore)
        .git_global(!no_ignore)
        .git_exclude(!no_ignore)
        .ignore(!no_ignore)
        .max_depth(max_depth)
        .threads(threads);
    if apply_default_noise {
        let root_set: Vec<PathBuf> = roots.to_vec();
        wb.filter_entry(move |e| {
            if e.depth() > 0 && e.file_type().map(|t| t.is_dir()).unwrap_or(false) {
                let name = e.file_name().to_string_lossy();
                if is_default_noise_dir(&name) && !root_set.iter().any(|r| r == e.path()) {
                    return false;
                }
            }
            true
        });
    }
    wb
}

fn type_extensions(ty: &str) -> &'static [&'static str] {
    match ty {
        "rs" | "rust" => &["rs"],
        "py" | "python" => &["py", "pyi", "pyw"],
        "js" | "javascript" => &["js", "mjs", "cjs", "jsx"],
        "ts" | "typescript" => &["ts", "mts", "cts", "tsx"],
        "go" | "golang" => &["go"],
        "java" => &["java"],
        "kt" | "kotlin" => &["kt", "kts"],
        "rb" | "ruby" => &["rb", "rake", "gemspec"],
        "cs" | "csharp" => &["cs", "csx"],
        "php" => &["php", "phtml"],
        "swift" => &["swift"],
        "zig" => &["zig"],
        "scala" => &["scala", "sc"],
        "dart" => &["dart"],
        "elixir" | "ex" => &["ex", "exs"],
        "perl" | "pl" => &["pl", "pm", "t"],
        "luau" | "lua" => &["luau", "lua"],
        "c" => &["c", "h"],
        "cpp" | "cxx" => &["cpp", "cc", "cxx", "hpp", "hh", "hxx", "h"],
        "json" => &["json", "jsonc", "jsonl"],
        "toml" => &["toml"],
        "xml" => &["xml", "xsd", "xsl", "svg"],
        "sql" => &["sql"],
        "proto" | "protobuf" => &["proto"],
        "vue" => &["vue"],
        "svelte" => &["svelte"],
        "tf" | "terraform" => &["tf", "tfvars"],
        "md" | "markdown" => &["md", "mdx", "markdown"],
        "sh" | "shell" | "bash" => &["sh", "bash", "zsh", "ksh"],
        "ps" | "ps1" | "powershell" => &["ps1", "psm1", "psd1"],
        "yaml" | "yml" => &["yaml", "yml"],
        "html" => &["html", "htm"],
        "css" => &["css", "scss", "sass", "less"],
        _ => &[],
    }
}

fn matches_single_type(ext_lower: &str, t: &str) -> bool {
    let exts = type_extensions(t);
    if exts.is_empty() {
        ext_lower == t
    } else {
        exts.contains(&ext_lower)
    }
}

fn matches_types(ext_lower: &str, types: &[String]) -> bool {
    if types.is_empty() {
        return true;
    }
    let mut has_include = false;
    let mut include_matched = false;
    for raw in types {
        if let Some(excluded) = raw.strip_prefix('!') {
            if matches_single_type(ext_lower, excluded) {
                return false;
            }
        } else {
            has_include = true;
            if !include_matched && matches_single_type(ext_lower, raw) {
                include_matched = true;
            }
        }
    }
    !has_include || include_matched
}

/// File-type selection for `-t` / `-T`.
pub(crate) enum FileTypes {
    /// fastsh's extension table: lowercased names, a leading `!` excludes.
    Builtin(Vec<String>),
    /// ripgrep's glob definitions plus the user's `--type-add` ones (matched on the file name,
    /// case-sensitively, as ripgrep does).
    Custom(ignore::types::Types),
}

impl FileTypes {
    /// No type filtering at all.
    pub(crate) fn none() -> Self {
        Self::Builtin(Vec::new())
    }

    fn matches(&self, path: &Path, ext_lower: &str, is_dir: bool) -> bool {
        match self {
            Self::Builtin(names) => matches_types(ext_lower, names),
            Self::Custom(types) => !types.matched(path, is_dir).is_ignore(),
        }
    }
}

/// Builds the `-t` / `-T` filter from the names as typed (a leading `!` marks `-T`).
///
/// Without `--type-add` the fastsh extension table is used unchanged. With it, ripgrep's
/// default definitions plus the user's are compiled, and every selected name additionally
/// keeps the extensions the fastsh table gives it, so adding an unrelated definition never
/// narrows what `-t py` or a bare-extension `-t log` matched before.
fn build_file_types(type_adds: &[&str], selected: &[String]) -> Result<FileTypes, String> {
    if type_adds.is_empty() {
        return Ok(FileTypes::Builtin(
            selected.iter().map(|t| t.to_ascii_lowercase()).collect(),
        ));
    }
    let mut tb = ignore::types::TypesBuilder::new();
    tb.add_defaults();
    for def in type_adds {
        tb.add_def(def)
            .map_err(|e| format!("invalid --type-add '{def}': {e}"))?;
    }
    let defined: HashSet<String> = tb
        .definitions()
        .iter()
        .map(|d| d.name().to_string())
        .collect();
    let mut resolved: Vec<(bool, String)> = Vec::with_capacity(selected.len());
    for raw in selected {
        let (negated, given) = match raw.strip_prefix('!') {
            Some(name) => (true, name),
            None => (false, raw.as_str()),
        };
        // A defined name is used exactly as typed; anything else is a lowercased fastsh name.
        let name = if defined.contains(given) {
            given.to_string()
        } else {
            given.to_ascii_lowercase()
        };
        let unknown = |_| format!("unrecognized file type '{given}'");
        let exts = type_extensions(&name);
        if !exts.is_empty() {
            for ext in exts {
                tb.add(&name, &format!("*.{ext}")).map_err(unknown)?;
            }
        } else if name != "all" && !defined.contains(&name) {
            tb.add(&name, &format!("*.{name}")).map_err(unknown)?;
        }
        resolved.push((negated, name));
    }
    for (negated, name) in &resolved {
        if *negated {
            tb.negate(name);
        } else {
            tb.select(name);
        }
    }
    tb.build()
        .map(FileTypes::Custom)
        .map_err(|e| format!("invalid --type-add: {e}"))
}

/// GNU `grep --include` / `--exclude` rules in command-line order (`true` = `--include`).
/// Each glob is matched against a file's base name; the last rule that matches decides, and a
/// file that no rule matches is searched unless the first rule is an `--include`.
pub(crate) struct NameFilter {
    rules: Vec<(bool, glob::Pattern)>,
}

impl NameFilter {
    fn allows(&self, file_name: &str) -> bool {
        match self
            .rules
            .iter()
            .rev()
            .find(|(_, pat)| pat.matches(file_name))
        {
            Some((include, _)) => *include,
            None => self.rules.first().is_none_or(|(include, _)| !*include),
        }
    }
}

// ============================================================================
// Unified `WorkspaceWalk`
// ============================================================================

pub(crate) struct WalkConfig<'a> {
    pub roots: &'a [PathBuf],
    pub cwd: &'a Path,
    pub standard_filters: bool,
    pub hidden: bool,
    pub no_ignore: bool,
    pub max_depth: Option<usize>,
    pub globs: &'a [String],
    pub types: &'a FileTypes,
    /// GNU `grep --include` / `--exclude` base-name rules; `None` for every other command.
    pub name_filter: Option<&'a NameFilter>,
}

#[derive(Clone, Debug)]
pub(crate) struct WalkedFile {
    pub abs_path: PathBuf,
    pub rel_path: String,
    pub watched: bool,
}

pub(crate) struct WalkedEntryRef<'a> {
    pub abs_path: &'a Path,
    pub rel_path: std::borrow::Cow<'a, str>,
    pub file_name: &'a str,
    pub ext_lower: &'a str,
    pub is_dir: bool,
    pub is_file: bool,
    pub is_symlink: bool,
    pub watched: bool,
}

impl WalkedEntryRef<'_> {
    fn to_owned_file(&self) -> WalkedFile {
        WalkedFile {
            abs_path: self.abs_path.to_path_buf(),
            rel_path: self.rel_path.as_ref().to_string(),
            watched: self.watched,
        }
    }
}

pub(crate) struct WalkOutcome {
    pub files: Vec<WalkedFile>,
    pub skipped_ignored: usize,
    pub errors: Vec<String>,
    pub aborted: bool,
}

struct VisitOutcome {
    errors: Vec<String>,
    skipped_ignored: usize,
    aborted: bool,
}

pub(crate) struct WorkspaceWalk;

impl WorkspaceWalk {
    pub(crate) fn compile_overrides(base: &Path, globs: &[String]) -> Result<Option<Override>, String> {
        if globs.is_empty() {
            return Ok(None);
        }
        let mut ob = OverrideBuilder::new(base);
        for raw in globs {
            let norm = raw.replace('\\', "/");
            ob.add(&norm)
                .map_err(|e| format!("invalid glob '{raw}': {e}"))?;
        }
        ob.build().map(Some).map_err(|e| format!("invalid glob: {e}"))
    }

    fn override_allows(ov: &Override, abs_path: &Path, is_dir: bool) -> bool {
        if ov.is_empty() {
            return true;
        }
        if ov.matched(abs_path, is_dir).is_ignore() {
            return false;
        }
        if ov.num_ignores() > 0 {
            let base = ov.path();
            let mut cur = abs_path.parent();
            while let Some(p) = cur {
                if !p.starts_with(base) || p == base {
                    break;
                }
                if ov.matched(p, true).is_ignore() {
                    return false;
                }
                cur = p.parent();
            }
        }
        true
    }

    fn count_skipped_root(roots: &[PathBuf], hidden: bool, no_ignore: bool, apply_default_noise: bool) -> usize {
        if hidden || no_ignore || roots.len() != 1 || !roots[0].is_dir() {
            return 0;
        }
        let mut count = 0usize;
        if let Ok(rd) = fs::read_dir(&roots[0]) {
            for ent in rd.flatten() {
                let n = ent.file_name().to_string_lossy().into_owned();
                if n.starts_with('.') || (apply_default_noise && is_default_noise_dir(&n)) {
                    count += 1;
                }
            }
        }
        count
    }

    fn override_base<'a>(roots: &'a [PathBuf], cwd: &'a Path) -> &'a Path {
        if roots.len() == 1 && roots[0].is_dir() {
            &roots[0]
        } else {
            cwd
        }
    }

    /// Unified file/entry collector used by `rg --files`, `fd`, and Phase 2C `outline`.
    pub(crate) fn collect_files(
        cfg: &WalkConfig<'_>,
        ctx: &ExecCtx,
        files_only: bool,
        include_root_dir: bool,
    ) -> Result<WalkOutcome, String> {
        let ov_base = Self::override_base(cfg.roots, cfg.cwd);
        let ov = Self::compile_overrides(ov_base, cfg.globs)?;
        let out_entries: Mutex<Vec<WalkedFile>> = Mutex::new(Vec::new());

        let outcome = Self::visit_entries_parallel(
            cfg,
            ctx,
            ov.as_ref(),
            false,
            files_only,
            include_root_dir,
            Vec::<WalkedFile>::new,
            |local, entry, _bytes| {
                local.push(entry.to_owned_file());
            },
            |mut local| {
                if !local.is_empty() {
                    if let Ok(mut g) = out_entries.lock() {
                        g.append(&mut local);
                    }
                }
            },
        )?;

        let files = out_entries.into_inner().unwrap_or_default();
        Ok(WalkOutcome {
            files,
            skipped_ignored: outcome.skipped_ignored,
            errors: outcome.errors,
            aborted: outcome.aborted,
        })
    }

    #[allow(clippy::too_many_arguments)]
    fn visit_entries_parallel<S, Init, Visit, Flush>(
        cfg: &WalkConfig<'_>,
        ctx: &ExecCtx,
        ov: Option<&Override>,
        cache_small_bytes: bool,
        files_only: bool,
        include_root_dir: bool,
        init_worker: Init,
        visit: Visit,
        flush_worker: Flush,
    ) -> Result<VisitOutcome, String>
    where
        S: Send,
        Init: Fn() -> S + Sync,
        Visit: Fn(&mut S, &WalkedEntryRef<'_>, Option<Arc<Vec<u8>>>) + Sync,
        Flush: Fn(S) + Sync,
    {
        Self::visit_entries_parallel_with_stop(
            cfg,
            ctx,
            ov,
            cache_small_bytes,
            files_only,
            include_root_dir,
            None,
            init_worker,
            visit,
            flush_worker,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn visit_entries_parallel_with_stop<S, Init, Visit, Flush>(
        cfg: &WalkConfig<'_>,
        ctx: &ExecCtx,
        ov: Option<&Override>,
        cache_small_bytes: bool,
        files_only: bool,
        include_root_dir: bool,
        early_stop: Option<&AtomicBool>,
        init_worker: Init,
        visit: Visit,
        flush_worker: Flush,
    ) -> Result<VisitOutcome, String>
    where
        S: Send,
        Init: Fn() -> S + Sync,
        Visit: Fn(&mut S, &WalkedEntryRef<'_>, Option<Arc<Vec<u8>>>) + Sync,
        Flush: Fn(S) + Sync,
    {
        if cfg.roots.is_empty() {
            return Ok(VisitOutcome {
                errors: Vec::new(),
                skipped_ignored: 0,
                aborted: false,
            });
        }
        if ctx.stats.abort_flag.load(Ordering::Relaxed) {
            return Ok(VisitOutcome {
                errors: Vec::new(),
                skipped_ignored: 0,
                aborted: true,
            });
        }

        let cache = workspace_cache::global();
        let cache_active = !ctx.stats.ephemeral && cache.is_enabled();
        // Cache eligibility is decoupled from walk filter semantics: with
        // `no_ignore`, `standard_filters` changes nothing about the walk, so
        // `grep` (always hidden+no_ignore) shares the `(hidden=true,
        // no_ignore=true)` tree records with `rg --hidden -u`.
        //
        // An ignore file above the root lies outside the watched tree, so editing it could
        // never invalidate a cached snapshot: ignore-aware walks under one bypass the cache.
        let cache_usable = cache_active
            && (cfg.standard_filters || cfg.no_ignore)
            && cfg.roots.len() == 1
            && cfg.roots[0].is_dir()
            && (cfg.no_ignore || !ancestor_ignore_affects_root(&cfg.roots[0]));
        let mut lead_guard: Option<TreeBuildGuard> = None;
        if cache_usable {
            let hot_tree = if ov.is_none() {
                match cache.get_or_lead_tree(
                    &cfg.roots[0],
                    cfg.hidden,
                    cfg.no_ignore,
                    cfg.max_depth,
                    Some(&ctx.stats.abort_flag),
                ) {
                    TreeLookup::Hit(tree) => Some(tree),
                    TreeLookup::Lead(guard) => {
                        lead_guard = Some(guard);
                        None
                    }
                    TreeLookup::Bypass => None,
                }
            } else {
                cache.get_tree(&cfg.roots[0], cfg.hidden, cfg.no_ignore, cfg.max_depth)
            };
            if let Some(tree) = hot_tree {
                let entries = &tree.entries;
                let tree_root = tree.root.as_path();
                if !entries.is_empty() {
                    const STEAL_CHUNK: usize = 16;
                    let _permit = WalkPermit::acquire();
                    let workers = _permit.threads().min(entries.len()).max(1);
                    let next_idx = AtomicUsize::new(0);
                    // Root-hoisted display formatter resolved ONCE for the entire tree (0 syscalls/entry).
                    let display_prefix = DisplayPrefix::resolve(cfg.cwd, tree_root);
                    std::thread::scope(|s| {
                        for _ in 0..workers {
                            let init_ref = &init_worker;
                            let visit_ref = &visit;
                            let flush_ref = &flush_worker;
                            let next_ref = &next_idx;
                            let display_ref = &display_prefix;
                            s.spawn(move || {
                                let mut state = init_ref();
                                loop {
                                    let start = next_ref.fetch_add(STEAL_CHUNK, Ordering::Relaxed);
                                    if start >= entries.len() {
                                        break;
                                    }
                                    let end = (start + STEAL_CHUNK).min(entries.len());
                                    for e in &entries[start..end] {
                                        if ctx.stats.abort_flag.load(Ordering::Relaxed)
                                            || early_stop.is_some_and(|s| s.load(Ordering::Relaxed))
                                        {
                                            break;
                                        }
                                        if files_only && !e.is_file {
                                            continue;
                                        }
                                        if ctx.root.is_some()
                                            && e.is_symlink
                                            && ctx
                                                .resolve_path(
                                                    cfg.cwd,
                                                    &e.abs_path.to_string_lossy(),
                                                    PathAccess::Read,
                                                )
                                                .is_err()
                                        {
                                            continue;
                                        }
                                        if !cfg.types.matches(&e.abs_path, &e.ext_lower, e.is_dir) {
                                            continue;
                                        }
                                        if !e.is_dir
                                            && cfg
                                                .name_filter
                                                .is_some_and(|nf| !nf.allows(&e.file_name))
                                        {
                                            continue;
                                        }
                                        if let Some(ov_ref) = ov {
                                            if !Self::override_allows(ov_ref, &e.abs_path, e.is_dir)
                                            {
                                                continue;
                                            }
                                        }
                                        let rel = if !e.rel_path.is_empty() {
                                            display_ref.format_rel(&e.rel_path)
                                        } else {
                                            display_ref.format_walk_entry(
                                                tree_root,
                                                &e.abs_path,
                                                None,
                                            )
                                        };
                                        let walked = WalkedEntryRef {
                                            abs_path: &e.abs_path,
                                            rel_path: rel,
                                            file_name: &e.file_name,
                                            ext_lower: &e.ext_lower,
                                            is_dir: e.is_dir,
                                            is_file: e.is_file,
                                            is_symlink: e.is_symlink,
                                            watched: true,
                                        };
                                        visit_ref(&mut state, &walked, None);
                                    }
                                    if ctx.stats.abort_flag.load(Ordering::Relaxed)
                                        || early_stop.is_some_and(|s| s.load(Ordering::Relaxed))
                                    {
                                        break;
                                    }
                                }
                                flush_ref(state);
                            });
                        }
                    });
                }
                return Ok(VisitOutcome {
                    errors: Vec::new(),
                    skipped_ignored: tree.skipped_ignored,
                    aborted: ctx.stats.abort_flag.load(Ordering::Relaxed),
                });
            }
        }

        let permit = WalkPermit::acquire();
        // Build output and dependency caches are pruned by default whether or not a `.gitignore`
        // or `.git` exists nearby; `-u` / `-I` (`no_ignore`) is the escape hatch, and a noise
        // directory named as a search root is always walked (see `build_walk`).
        let apply_default_noise = cfg.standard_filters && !cfg.no_ignore;
        let walk_ticket: Option<(Arc<DirWatcher>, u64)> = if cache_usable {
            cache.begin_watched_walk(&cfg.roots[0])
        } else {
            None
        };
        let (reset_epoch_before, mutation_seq_before) = walk_ticket
            .as_ref()
            .map(|(dw, _)| dw.snapshot_epochs())
            .unwrap_or((0, 0));
        // Only populate the unfiltered `(root, hidden, no_ignore, max_depth)` cache when no glob overrides filter the walk.
        let record_tree = walk_ticket.is_some() && ov.is_none();
        let root_is_canonical = record_tree
            && canonicalize_clean(&cfg.roots[0])
                .is_ok_and(|c| workspace_cache::paths_equal_raw(&cfg.roots[0], &c));
        let saw_reparse_dir = AtomicBool::new(false);
        let collect_small_bytes = cache_small_bytes && record_tree;
        let mut wb = build_walk(
            cfg.roots,
            cfg.standard_filters,
            cfg.hidden,
            cfg.no_ignore,
            cfg.max_depth,
            apply_default_noise,
            permit.threads(),
        );
        if let Some(ov_ref) = ov {
            wb.overrides(ov_ref.clone());
        }

        let collected_tree: Arc<Mutex<Vec<CachedFileEntry>>> = Arc::new(Mutex::new(Vec::new()));
        let collected_bytes: SharedCachedByteRecords = Arc::new(Mutex::new(Vec::new()));
        let collected_binaries: SharedBinaryProbeRecords = Arc::new(Mutex::new(Vec::new()));
        let errors: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let base_root = cfg.roots[0].clone();
        let single_root_display: Option<DisplayPrefix> =
            (cfg.roots.len() == 1).then(|| DisplayPrefix::resolve(cfg.cwd, &base_root));

        struct WorkerFlush<'a, S, Flush: Fn(S) + Sync> {
            state: Option<S>,
            flush_fn: &'a Flush,
            local_tree: Vec<CachedFileEntry>,
            local_bytes: Vec<CachedByteRecord>,
            local_bytes_total: usize,
            local_binaries: Vec<BinaryProbeRecord>,
            local_errs: Vec<String>,
            shared_tree: Arc<Mutex<Vec<CachedFileEntry>>>,
            shared_bytes: SharedCachedByteRecords,
            shared_binaries: SharedBinaryProbeRecords,
            shared_errs: Arc<Mutex<Vec<String>>>,
        }
        impl<S, Flush: Fn(S) + Sync> Drop for WorkerFlush<'_, S, Flush> {
            fn drop(&mut self) {
                if let Some(s) = self.state.take() {
                    (self.flush_fn)(s);
                }
                if !self.local_tree.is_empty() {
                    if let Ok(mut g) = self.shared_tree.lock() {
                        g.append(&mut self.local_tree);
                    }
                }
                if !self.local_bytes.is_empty() {
                    if let Ok(mut g) = self.shared_bytes.lock() {
                        g.append(&mut self.local_bytes);
                    }
                }
                if !self.local_binaries.is_empty() {
                    if let Ok(mut g) = self.shared_binaries.lock() {
                        g.append(&mut self.local_binaries);
                    }
                }
                if !self.local_errs.is_empty() {
                    if let Ok(mut g) = self.shared_errs.lock() {
                        g.append(&mut self.local_errs);
                    }
                }
            }
        }

        std::thread::scope(|_scope| {
            wb.build_parallel().run(|| {
                let mut wf = WorkerFlush {
                    state: Some(init_worker()),
                    flush_fn: &flush_worker,
                    local_tree: Vec::new(),
                    local_bytes: Vec::new(),
                    local_bytes_total: 0,
                    local_binaries: Vec::new(),
                    local_errs: Vec::new(),
                    shared_tree: collected_tree.clone(),
                    shared_bytes: collected_bytes.clone(),
                    shared_binaries: collected_binaries.clone(),
                    shared_errs: errors.clone(),
                };
                let visit_ref = &visit;
                let saw_reparse_ref = &saw_reparse_dir;
                let base_root_w = base_root.clone();
                let root_disp_ref = single_root_display.as_ref();

                Box::new(move |entry| {
                    if ctx.stats.abort_flag.load(Ordering::Relaxed)
                        || early_stop.is_some_and(|s| s.load(Ordering::Relaxed))
                    {
                        return WalkState::Quit;
                    }
                    let e = match entry {
                        Ok(e) => e,
                        Err(err) => {
                            wf.local_errs.push(err.to_string());
                            return WalkState::Continue;
                        }
                    };
                    if !include_root_dir && e.depth() == 0 && e.file_type().is_some_and(|t| t.is_dir()) {
                        return WalkState::Continue;
                    }
                    if ctx.root.is_some()
                        && e.path_is_symlink()
                        && ctx
                            .resolve_path(cfg.cwd, &e.path().to_string_lossy(), PathAccess::Read)
                            .is_err()
                    {
                        return WalkState::Continue;
                    }
                    let path = e.path();
                    let ft = e.file_type();
                    let is_f = ft.map(|t| t.is_file()).unwrap_or(false);
                    let is_d = ft.map(|t| t.is_dir()).unwrap_or(false);
                    let is_l = ft.map(|t| t.is_symlink()).unwrap_or(false);
                    if record_tree && ((is_d && e.depth() > 0) || is_l) {
                        let is_reparse = is_l
                            || e.path_is_symlink()
                            || e.metadata().is_ok_and(|m| {
                                #[cfg(windows)]
                                {
                                    (m.file_attributes() & 0x0400) != 0
                                }
                                #[cfg(not(windows))]
                                {
                                    let _ = m;
                                    false
                                }
                            });
                        if is_reparse {
                            saw_reparse_ref.store(true, Ordering::Relaxed);
                        }
                    }
                    let file_name = path
                        .file_name()
                        .and_then(|n| n.to_str())
                        .unwrap_or("")
                        .to_string();
                    let ext_lower = if is_f {
                        path.extension()
                            .and_then(|x| x.to_str())
                            .map(|x| x.to_ascii_lowercase())
                            .unwrap_or_default()
                    } else {
                        String::new()
                    };

                    // Preserve files, symlinks, and non-root directories in the cached snapshot.
                    let rel_from_base: Option<String> = if record_tree || root_disp_ref.is_some() {
                        Some(if let Ok(r) = path.strip_prefix(&base_root_w) {
                            let s = r.to_string_lossy();
                            if s.is_empty() {
                                ".".to_string()
                            } else if memchr::memchr(b'\\', s.as_bytes()).is_none() {
                                s.into_owned()
                            } else {
                                s.replace('\\', "/")
                            }
                        } else {
                            format_path_display(&base_root_w, path)
                        })
                    } else {
                        None
                    };
                    if record_tree && (is_f || is_l || (is_d && e.depth() > 0)) {
                        wf.local_tree.push(CachedFileEntry {
                            abs_path: path.to_path_buf(),
                            rel_path: rel_from_base.clone().unwrap_or_default(),
                            file_name: file_name.clone(),
                            ext_lower: ext_lower.clone(),
                            is_dir: is_d,
                            is_file: is_f,
                            is_symlink: is_l,
                        });
                    }
                    if files_only && !is_f {
                        return WalkState::Continue;
                    }
                    if !cfg.types.matches(path, &ext_lower, is_d) {
                        return WalkState::Continue;
                    }
                    if !is_d && cfg.name_filter.is_some_and(|nf| !nf.allows(&file_name)) {
                        return WalkState::Continue;
                    }
                    if let Some(ov_ref) = ov {
                        if !Self::override_allows(ov_ref, path, is_d) {
                            return WalkState::Continue;
                        }
                    }

                    let preloaded = if collect_small_bytes && is_f {
                        if let Some(cached) = cache.probe_raw_watched_bytes(path) {
                            Some(cached)
                        } else {
                            fs::File::open(path).ok().and_then(|mut f| {
                                let m = f.metadata().ok()?;
                                let is_reparse_file = {
                                    #[cfg(windows)]
                                    {
                                        (m.file_attributes() & 0x0400) != 0
                                    }
                                    #[cfg(not(windows))]
                                    {
                                        false
                                    }
                                };
                                let can_cache_entry = !is_l
                                    && !e.path_is_symlink()
                                    && !m.file_type().is_symlink()
                                    && !is_reparse_file
                                    && m.is_file();
                                let (sz, mt) = workspace_cache::metadata_sig(&m);
                                if sz <= workspace_cache::MAX_SINGLE_CACHED_FILE_BYTES as u64 {
                                    let mut bytes = Vec::with_capacity(sz as usize);
                                    std::io::Read::take(
                                        &mut f,
                                        (workspace_cache::MAX_SINGLE_CACHED_FILE_BYTES + 1) as u64,
                                    )
                                    .read_to_end(&mut bytes)
                                    .ok()?;
                                    if bytes.len() > workspace_cache::MAX_SINGLE_CACHED_FILE_BYTES {
                                        return None;
                                    }
                                    let arc_bytes = Arc::new(bytes);
                                    if can_cache_entry {
                                        let sample = &arc_bytes[..arc_bytes.len().min(8192)];
                                        if workspace_cache::is_binary_sample(sample) {
                                            wf.local_binaries.push((path.to_path_buf(), sz, mt));
                                        } else if wf.local_bytes_total < 8 * 1024 * 1024 {
                                            wf.local_bytes_total += arc_bytes.len();
                                            wf.local_bytes.push((
                                                path.to_path_buf(),
                                                sz,
                                                mt,
                                                arc_bytes.clone(),
                                            ));
                                        }
                                    }
                                    Some(arc_bytes)
                                } else {
                                    if can_cache_entry {
                                        let mut probe = [0u8; 8192];
                                        if let Ok(n) = f.read(&mut probe) {
                                            if workspace_cache::is_binary_sample(&probe[..n]) {
                                                wf.local_binaries.push((path.to_path_buf(), sz, mt));
                                            }
                                        }
                                    }
                                    None
                                }
                            })
                        }
                    } else {
                        None
                    };

                    let rel = match (root_disp_ref, rel_from_base.as_deref()) {
                        (Some(dp), Some(r)) => dp.format_rel(r),
                        _ => std::borrow::Cow::Owned(format_path_display(cfg.cwd, path)),
                    };
                    let walked = WalkedEntryRef {
                        abs_path: path,
                        rel_path: rel,
                        file_name: &file_name,
                        ext_lower: &ext_lower,
                        is_dir: is_d,
                        is_file: is_f,
                        is_symlink: is_l,
                        watched: record_tree,
                    };
                    if let Some(ref mut s) = wf.state {
                        visit_ref(s, &walked, preloaded);
                    }
                    if ctx.stats.abort_flag.load(Ordering::Relaxed)
                        || early_stop.is_some_and(|s| s.load(Ordering::Relaxed))
                    {
                        WalkState::Quit
                    } else {
                        WalkState::Continue
                    }
                })
            });
        });

        let aborted = ctx.stats.abort_flag.load(Ordering::Relaxed);
        let stopped_early = early_stop.is_some_and(|s| s.load(Ordering::Relaxed));
        let errs = errors
            .lock()
            .map_err(|_| "lock poisoned".to_string())?
            .clone();
        let skipped_ignored =
            Self::count_skipped_root(cfg.roots, cfg.hidden, cfg.no_ignore, apply_default_noise);

        if let Some((dw, tree_epoch)) =
            walk_ticket.filter(|_| record_tree && errs.is_empty() && !aborted && !stopped_early)
        {
            let tree_vec =
                std::mem::take(&mut *collected_tree.lock().unwrap_or_else(|e| e.into_inner()));
            cache.put_tree(
                &cfg.roots[0],
                cfg.hidden,
                cfg.no_ignore,
                cfg.max_depth,
                tree_vec,
                skipped_ignored,
                Some((dw.clone(), tree_epoch)),
            );
            if cache_small_bytes {
                let batch_bytes =
                    std::mem::take(&mut *collected_bytes.lock().unwrap_or_else(|e| e.into_inner()));
                let batch_bins = std::mem::take(
                    &mut *collected_binaries.lock().unwrap_or_else(|e| e.into_inner()),
                );
                let epoch_clean = dw.is_unchanged(reset_epoch_before, mutation_seq_before);
                let can_fast_insert = root_is_canonical && !saw_reparse_dir.load(Ordering::Relaxed);
                if can_fast_insert && epoch_clean {
                    cache.put_watched_walk_bytes_batch(
                        &dw,
                        reset_epoch_before,
                        mutation_seq_before,
                        batch_bytes,
                    );
                    cache.put_watched_walk_binary_batch(
                        &dw,
                        reset_epoch_before,
                        mutation_seq_before,
                        batch_bins,
                    );
                } else if !can_fast_insert || batch_bytes.len() <= 64 {
                    cache.put_file_bytes_batch(batch_bytes);
                    cache.put_binary_batch(batch_bins);
                }
            }
        }
        drop(lead_guard);

        Ok(VisitOutcome {
            errors: errs,
            skipped_ignored,
            aborted,
        })
    }
}

// ============================================================================
// Built-in: `rg` / `grep` (parallel `WorkspaceWalk` + `grep-searcher` + `grep-regex`)
// ============================================================================

pub(super) const RG_FLAGS: &[FlagSpec] = &[
    FlagSpec::flag("ignore_case", Some('i'), Some("ignore-case")),
    FlagSpec::flag("smart_case", Some('S'), Some("smart-case")),
    FlagSpec::flag("case_sensitive", Some('s'), Some("case-sensitive")),
    FlagSpec::flag("fixed_strings", Some('F'), Some("fixed-strings")),
    FlagSpec::flag("word_regexp", Some('w'), Some("word-regexp")),
    FlagSpec::flag("invert_match", Some('v'), Some("invert-match")),
    FlagSpec::flag("line_number", Some('n'), Some("line-number")),
    FlagSpec::flag("no_line_number", Some('N'), Some("no-line-number")),
    FlagSpec::flag("files_with_matches", Some('l'), Some("files-with-matches")),
    FlagSpec::flag("count", Some('c'), Some("count")),
    FlagSpec::flag("counts", None, Some("counts")),
    FlagSpec::flag("files", None, Some("files")),
    FlagSpec::flag("quiet", Some('q'), Some("quiet")),
    FlagSpec::flag("only_matching", Some('o'), Some("only-matching")),
    FlagSpec::flag("hidden", Some('.'), Some("hidden")),
    FlagSpec::flag("no_ignore", Some('u'), Some("no-ignore")).with_aliases(&["no-ignore-vcs"]),
    FlagSpec::flag("with_filename", Some('H'), Some("with-filename")),
    FlagSpec::flag("no_filename", Some('h'), Some("no-filename")),
    FlagSpec::flag("no_filename", Some('I'), None),
    FlagSpec::flag("text", Some('a'), Some("text")),
    FlagSpec::flag("recursive", Some('r'), Some("recursive")),
    FlagSpec::flag("recursive", Some('R'), None),
    FlagSpec::flag("extended_regexp", None, Some("extended-regexp")),
    FlagSpec::flag("no_heading", None, Some("no-heading")),
    FlagSpec::opt_str("color", None, Some("color")),
    FlagSpec::str("glob", Some('g'), Some("glob")),
    FlagSpec::str("type", Some('t'), Some("type")),
    FlagSpec::str("type_not", Some('T'), Some("type-not")),
    FlagSpec::u64_range("max_count", Some('m'), Some("max-count"), 0, u64::MAX),
    FlagSpec::usize_range("max_depth", None, Some("max-depth"), 0, usize::MAX),
    FlagSpec::usize_range("before_context", Some('B'), Some("before-context"), 0, usize::MAX),
    FlagSpec::usize_range("after_context", Some('A'), Some("after-context"), 0, usize::MAX),
    FlagSpec::usize_range("context", Some('C'), Some("context"), 0, usize::MAX),
    FlagSpec::str("regexp", Some('e'), Some("regexp")),
    FlagSpec::str("encoding", Some('E'), Some("encoding")),
    FlagSpec::flag("no_messages", None, Some("no-messages")),
    FlagSpec::flag("line_regexp", Some('x'), Some("line-regexp")),
    FlagSpec::str("type_add", None, Some("type-add")),
    FlagSpec::usize_range("max_columns", Some('M'), Some("max-columns"), 0, usize::MAX),
];

pub(super) const GREP_FLAGS: &[FlagSpec] = &[
    FlagSpec::flag("ignore_case", Some('i'), Some("ignore-case")),
    FlagSpec::flag("smart_case", Some('S'), Some("smart-case")),
    FlagSpec::flag("case_sensitive", Some('s'), Some("case-sensitive")),
    FlagSpec::flag("fixed_strings", Some('F'), Some("fixed-strings")),
    FlagSpec::flag("word_regexp", Some('w'), Some("word-regexp")),
    FlagSpec::flag("invert_match", Some('v'), Some("invert-match")),
    FlagSpec::flag("line_number", Some('n'), Some("line-number")),
    FlagSpec::flag("no_line_number", Some('N'), Some("no-line-number")),
    FlagSpec::flag("files_with_matches", Some('l'), Some("files-with-matches")),
    FlagSpec::flag("count", Some('c'), Some("count")),
    FlagSpec::flag("counts", None, Some("counts")),
    FlagSpec::flag("files", None, Some("files")),
    FlagSpec::flag("quiet", Some('q'), Some("quiet")),
    FlagSpec::flag("only_matching", Some('o'), Some("only-matching")),
    FlagSpec::flag("hidden", Some('.'), Some("hidden")),
    FlagSpec::flag("no_ignore", Some('u'), Some("no-ignore")).with_aliases(&["no-ignore-vcs"]),
    FlagSpec::flag("with_filename", Some('H'), Some("with-filename")),
    FlagSpec::flag("no_filename", Some('h'), Some("no-filename")),
    FlagSpec::flag("ignore_binary", Some('I'), None),
    FlagSpec::flag("text", Some('a'), Some("text")),
    FlagSpec::flag("recursive", Some('r'), Some("recursive")),
    FlagSpec::flag("recursive", Some('R'), None),
    FlagSpec::flag("extended_regexp", Some('E'), Some("extended-regexp")),
    FlagSpec::flag("no_heading", None, Some("no-heading")),
    FlagSpec::opt_str("color", None, Some("color")),
    FlagSpec::str("glob", Some('g'), Some("glob")),
    FlagSpec::str("type", Some('t'), Some("type")),
    FlagSpec::str("type_not", Some('T'), Some("type-not")),
    FlagSpec::u64_range("max_count", Some('m'), Some("max-count"), 0, u64::MAX),
    FlagSpec::usize_range("max_depth", None, Some("max-depth"), 0, usize::MAX),
    FlagSpec::usize_range("before_context", Some('B'), Some("before-context"), 0, usize::MAX),
    FlagSpec::usize_range("after_context", Some('A'), Some("after-context"), 0, usize::MAX),
    FlagSpec::usize_range("context", Some('C'), Some("context"), 0, usize::MAX),
    FlagSpec::str("regexp", Some('e'), Some("regexp")),
    FlagSpec::str("encoding", None, Some("encoding")),
    FlagSpec::flag("no_messages", None, Some("no-messages")),
    FlagSpec::flag("line_regexp", Some('x'), Some("line-regexp")),
    FlagSpec::str("include", None, Some("include")),
    FlagSpec::str("exclude", None, Some("exclude")),
    FlagSpec::str("exclude_dir", None, Some("exclude-dir")),
];

pub(super) struct SearchCommand {
    pub is_rg: bool,
    pub ctx: ExecCtx,
}

impl ShellCommand for SearchCommand {
    fn execute(&self, context: ShellCommandContext) -> LocalBoxFuture<'static, ExecuteResult> {
        self.ctx.stats.used_builtin.store(true, Ordering::Relaxed);
        let is_rg = self.is_rg;
        let ctx = self.ctx.clone();
        async move {
            let args = arg_strings(&context.args);
            let cwd = context.state.cwd().clone();
            let env = context.state.env_vars().clone();
            let mut stdout = context.stdout;
            let mut stderr = context.stderr;
            let has_stdin = stdin_is_connected(&context.stdin);
            let mut stdin = context.stdin;

            let code = tokio::task::spawn_blocking(move || {
                match run_search_sync(
                    is_rg,
                    &args,
                    &cwd,
                    has_stdin,
                    Some(&mut stdin),
                    Some(&env),
                    &ctx,
                ) {
                    Ok((code, out, err)) => {
                        if !out.is_empty() {
                            let _ = stdout.write_all(out.as_bytes());
                        }
                        if !err.is_empty() {
                            let _ = stderr.write_all(err.as_bytes());
                        }
                        code
                    }
                    Err((code, err)) => {
                        let _ = stderr.write_line(&err);
                        code
                    }
                }
            })
            .await
            .unwrap_or(2);
            ExecuteResult::from_exit_code(code)
        }
        .boxed_local()
    }
}

struct SearchSink<'a> {
    matcher: &'a grep_regex::RegexMatcher,
    prefix_name: Option<&'a str>,
    invert_match: bool,
    only_matching: bool,
    quiet: bool,
    count_only: bool,
    files_with_matches: bool,
    line_nums: bool,
    out: &'a mut String,
    count: u64,
    found_any: Option<&'a AtomicBool>,
    abort_flag: Option<&'a AtomicBool>,
    binary_offset: Option<u64>,
    line_output: LineOutput,
}

/// How each printed line is rendered, shared by every search path.
#[derive(Clone, Copy, Default)]
struct LineOutput {
    /// `rg -M N`: a line (or, under `-o`, a match) longer than `N` bytes is replaced by a
    /// short notice. The line terminator is not counted. `None` means no limit.
    max_columns: Option<usize>,
    /// GNU `grep`: end every printed line the way its source line ended, so a `\r\n` file
    /// is echoed as `\r\n` and a `\n` file as `\n`. `rg` always normalizes to `\n`.
    keep_eol: bool,
}

const OMITTED_MATCHING_LINE: &str = "[Omitted long matching line]";
const OMITTED_CONTEXT_LINE: &str = "[Omitted long context line]";

fn trim_crlf_bytes(mut s: &[u8]) -> &[u8] {
    while s.last().is_some_and(|&b| b == b'\n' || b == b'\r') {
        s = &s[..s.len() - 1];
    }
    s
}

/// Splits a line handed over by the searcher into its text and the terminator to print.
/// With `keep_eol` exactly one terminator is cut off and returned as found (`"\r\n"` or
/// `"\n"`), so the line is reprinted byte for byte; a final line without one gets `"\n"`.
/// Otherwise every trailing CR/LF is dropped and the line ends in `"\n"`.
fn split_sunk_line(raw: &[u8], keep_eol: bool) -> (&[u8], &'static str) {
    if !keep_eol {
        return (trim_crlf_bytes(raw), "\n");
    }
    if let Some(body) = raw.strip_suffix(b"\r\n") {
        (body, "\r\n")
    } else {
        (raw.strip_suffix(b"\n").unwrap_or(raw), "\n")
    }
}

impl Sink for SearchSink<'_> {
    type Error = io::Error;

    fn matched(
        &mut self,
        _searcher: &grep_searcher::Searcher,
        mat: &SinkMatch<'_>,
    ) -> Result<bool, Self::Error> {
        if self.abort_flag.is_some_and(|f| f.load(Ordering::Relaxed)) {
            return Ok(false);
        }
        self.count += 1;
        if let Some(flag) = self.found_any {
            flag.store(true, Ordering::Relaxed);
        }
        if self.quiet || self.files_with_matches {
            return Ok(false);
        }
        if self.count_only {
            return Ok(true);
        }
        let lnum = mat.line_number().unwrap_or(0);
        let max_columns = self.line_output.max_columns;
        if self.only_matching && !self.invert_match {
            let line_bytes = trim_crlf_bytes(mat.bytes());
            let _ = self.matcher.find_iter(line_bytes, |m| {
                let piece = &line_bytes[m.start()..m.end()];
                // Under `-o` the limit applies to each printed match, not to the whole line.
                let snip = if max_columns.is_some_and(|max| piece.len() > max) {
                    std::borrow::Cow::Borrowed(OMITTED_MATCHING_LINE)
                } else {
                    String::from_utf8_lossy(piece)
                };
                let _ = match (self.prefix_name, self.line_nums) {
                    (Some(p), true) => writeln!(self.out, "{p}:{lnum}:{snip}"),
                    (Some(p), false) => writeln!(self.out, "{p}:{snip}"),
                    (None, true) => writeln!(self.out, "{lnum}:{snip}"),
                    (None, false) => writeln!(self.out, "{snip}"),
                };
                true
            });
        } else {
            let (line_bytes, eol) = split_sunk_line(mat.bytes(), self.line_output.keep_eol);
            let text = if max_columns.is_some_and(|max| line_bytes.len() > max) {
                // Same wording as ripgrep: the match count where there is one to count.
                let mut hits = 0usize;
                if !self.invert_match {
                    let _ = self.matcher.find_iter(line_bytes, |_| {
                        hits += 1;
                        true
                    });
                }
                if hits == 0 {
                    std::borrow::Cow::Borrowed(OMITTED_MATCHING_LINE)
                } else {
                    std::borrow::Cow::Owned(format!("[Omitted long line with {hits} matches]"))
                }
            } else {
                String::from_utf8_lossy(line_bytes)
            };
            let _ = match (self.prefix_name, self.line_nums) {
                (Some(p), true) => write!(self.out, "{p}:{lnum}:{text}{eol}"),
                (Some(p), false) => write!(self.out, "{p}:{text}{eol}"),
                (None, true) => write!(self.out, "{lnum}:{text}{eol}"),
                (None, false) => write!(self.out, "{text}{eol}"),
            };
        }
        Ok(true)
    }

    fn context(
        &mut self,
        _searcher: &grep_searcher::Searcher,
        ctx: &SinkContext<'_>,
    ) -> Result<bool, Self::Error> {
        if self.quiet || self.count_only || self.files_with_matches || self.only_matching {
            return Ok(true);
        }
        if !matches!(ctx.kind(), SinkContextKind::Before | SinkContextKind::After) {
            return Ok(true);
        }
        let (line_bytes, eol) = split_sunk_line(ctx.bytes(), self.line_output.keep_eol);
        let too_long = self
            .line_output
            .max_columns
            .is_some_and(|max| line_bytes.len() > max);
        let text = if too_long {
            std::borrow::Cow::Borrowed(OMITTED_CONTEXT_LINE)
        } else {
            String::from_utf8_lossy(line_bytes)
        };
        let lnum = ctx.line_number().unwrap_or(0);
        let _ = match (self.prefix_name, self.line_nums) {
            (Some(p), true) => write!(self.out, "{p}-{lnum}-{text}{eol}"),
            (Some(p), false) => write!(self.out, "{p}-{text}{eol}"),
            (None, true) => write!(self.out, "{lnum}-{text}{eol}"),
            (None, false) => write!(self.out, "{text}{eol}"),
        };
        Ok(true)
    }

    fn context_break(&mut self, _searcher: &grep_searcher::Searcher) -> Result<bool, Self::Error> {
        if !self.quiet
            && !self.count_only
            && !self.files_with_matches
            && !self.only_matching
            && !self.out.is_empty()
        {
            self.out.push_str("--\n");
        }
        Ok(true)
    }

    fn finish(
        &mut self,
        _searcher: &grep_searcher::Searcher,
        finish: &SinkFinish,
    ) -> Result<(), Self::Error> {
        self.binary_offset = finish.binary_byte_offset();
        Ok(())
    }
}

#[allow(clippy::too_many_arguments)]
fn search_slice_matches(
    searcher: &mut grep_searcher::Searcher,
    matcher: &grep_regex::RegexMatcher,
    buf: &[u8],
    invert_match: bool,
    only_matching: bool,
    quiet: bool,
    count_only: bool,
    files_with_matches: bool,
    line_nums: bool,
    prefix_name: Option<&str>,
    line_output: LineOutput,
) -> Result<(u64, String, Option<u64>), String> {
    let mut out = String::new();
    let mut sink = SearchSink {
        matcher,
        prefix_name,
        invert_match,
        only_matching,
        quiet,
        count_only,
        files_with_matches,
        line_nums,
        out: &mut out,
        count: 0,
        found_any: None,
        abort_flag: None,
        binary_offset: None,
        line_output,
    };
    searcher
        .search_slice(matcher, buf, &mut sink)
        .map_err(|e| format!("search error: {e}"))?;
    let count = sink.count;
    let binary_offset = sink.binary_offset;
    Ok((count, out, binary_offset))
}

fn build_searcher(
    bin_det: BinaryDetection,
    invert_match: bool,
    before_ctx: usize,
    after_ctx: usize,
    max_count: Option<u64>,
    grep_encoding: Option<grep_searcher::Encoding>,
    bom_sniffing: bool,
) -> grep_searcher::Searcher {
    let mut b = SearcherBuilder::new();
    b.binary_detection(bin_det)
        .line_terminator(grep_matcher::LineTerminator::crlf())
        .line_number(true)
        .invert_match(invert_match)
        .before_context(before_ctx)
        .after_context(after_ctx)
        .max_matches(max_count)
        .bom_sniffing(bom_sniffing);
    if grep_encoding.is_some() {
        b.encoding(grep_encoding);
    }
    b.build()
}

fn format_count_line(display: &str, count: u64, show_prefix: bool) -> String {
    if show_prefix {
        format!("{display}:{count}\n")
    } else {
        format!("{count}\n")
    }
}

/// Translates a POSIX basic regular expression (GNU `grep` default syntax)
/// into the extended syntax the Rust regex engine speaks: in BRE, `\(`, `\)`,
/// `\{`, `\}`, `\|`, `\+`, `\?` are operators while the bare characters are
/// literals, so the two forms swap. Bracket expressions pass through
/// verbatim; POSIX classes inside them (`[:alpha:]`, `[=a=]`, `[.-.]`) are
/// copied whole so their `]` never closes the outer bracket early.
fn basic_regex_to_rust(pattern: &str) -> String {
    const OPERATORS: &str = "(){}+?|";

    let chars: Vec<char> = pattern.chars().collect();
    let mut out = String::with_capacity(pattern.len() + 8);
    let mut i = 0usize;
    // `*` is literal at the start of a BRE (or of a group / alternative).
    let mut at_expr_start = true;
    while i < chars.len() {
        let ch = chars[i];
        match ch {
            '\\' => {
                i += 1;
                let Some(&escaped) = chars.get(i) else {
                    out.push_str("\\\\");
                    break;
                };
                i += 1;
                if !OPERATORS.contains(escaped) {
                    out.push('\\');
                }
                out.push(escaped);
                // Rust escapes like `\p{Greek}` / `\x{41}` carry braces that are
                // not interval quantifiers: copy their body verbatim.
                if matches!(escaped, 'p' | 'P' | 'x' | 'u' | 'U') && chars.get(i) == Some(&'{') {
                    while let Some(&c) = chars.get(i) {
                        out.push(c);
                        i += 1;
                        if c == '}' {
                            break;
                        }
                    }
                }
                at_expr_start = matches!(escaped, '(' | '|');
            }
            '[' => {
                out.push('[');
                i += 1;
                if chars.get(i) == Some(&'^') {
                    out.push('^');
                    i += 1;
                }
                // A leading `]` is a literal member of the class.
                if chars.get(i) == Some(&']') {
                    out.push(']');
                    i += 1;
                }
                while let Some(&c) = chars.get(i) {
                    if c == '[' && matches!(chars.get(i + 1), Some(':' | '=' | '.')) {
                        let delim = chars[i + 1];
                        let close = (i + 2..chars.len().saturating_sub(1))
                            .find(|&j| chars[j] == delim && chars[j + 1] == ']');
                        if let Some(end) = close {
                            out.extend(&chars[i..end + 2]);
                            i = end + 2;
                            continue;
                        }
                    }
                    if c == '\\' {
                        // Keep Rust escape semantics inside classes (`[\t\]]`).
                        out.push('\\');
                        i += 1;
                        if let Some(&n) = chars.get(i) {
                            out.push(n);
                            i += 1;
                        }
                        continue;
                    }
                    if c == '[' {
                        // A literal `[` inside a class must not open a nested set in Rust.
                        out.push_str("\\[");
                        i += 1;
                        continue;
                    }
                    out.push(c);
                    i += 1;
                    if c == ']' {
                        break;
                    }
                }
                at_expr_start = false;
            }
            '*' if at_expr_start => {
                out.push_str("\\*");
                i += 1;
                at_expr_start = false;
            }
            _ => {
                if OPERATORS.contains(ch) {
                    out.push('\\');
                }
                out.push(ch);
                i += 1;
                at_expr_start = ch == '^' && out.len() == 1;
            }
        }
    }
    out
}

/// Error text for a pattern the regex engine rejected. The usual cause is a literal string
/// that happens to contain regex metacharacters, so unless `-F` is already on the message
/// ends with the two ways out.
fn invalid_pattern_message(what: &str, err: &dyn std::fmt::Display, fixed_strings: bool) -> String {
    if fixed_strings {
        format!("{what}: {err}")
    } else {
        format!("{what}: {err}\n(hint: use -F for literal or escape regex metacharacters)")
    }
}

fn search_exit_code(found: bool, quiet: bool, had_error: bool) -> i32 {
    if had_error && !(quiet && found) {
        2
    } else {
        i32::from(!found)
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum CaseMode {
    Sensitive,
    Insensitive,
    Smart,
}

impl CaseMode {
    fn apply(self, builder: &mut RegexMatcherBuilder) {
        match self {
            Self::Sensitive => {}
            Self::Insensitive => {
                builder.case_insensitive(true);
            }
            Self::Smart => {
                builder.case_smart(true);
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn search_one_file(
    path: &Path,
    display: &str,
    preloaded_bytes: Option<Arc<Vec<u8>>>,
    is_explicit: bool,
    watched: bool,
    matcher: &grep_regex::RegexMatcher,
    active_searcher: &mut grep_searcher::Searcher,
    fallback_searcher: Option<&mut grep_searcher::Searcher>,
    invert_match: bool,
    only_matching: bool,
    quiet: bool,
    count_only: bool,
    files_with_matches: bool,
    show_prefix: bool,
    line_nums: bool,
    text_mode: bool,
    encoding_mode: EncodingMode,
    fallback_enc: Option<&'static encoding_rs::Encoding>,
    found_any: &AtomicBool,
    abort_flag: &AtomicBool,
    emit_zero_counts: bool,
    line_output: LineOutput,
) -> Result<Option<String>, io::Error> {
    let mut file_out = String::new();
    let prefix_opt = if show_prefix { Some(display) } else { None };
    // GNU `grep -c` prints `0` / `file:0` for files without matches; `rg -c`
    // omits them. `-l` and `-q` take precedence over `-c`.
    let zero_count_line = || -> Option<String> {
        (emit_zero_counts && count_only && !files_with_matches && !quiet)
            .then(|| format_count_line(display, 0, show_prefix))
    };
    let mut sink = SearchSink {
        matcher,
        prefix_name: prefix_opt,
        invert_match,
        only_matching,
        quiet,
        count_only,
        files_with_matches,
        line_nums,
        out: &mut file_out,
        count: 0,
        found_any: Some(found_any),
        abort_flag: Some(abort_flag),
        binary_offset: None,
        line_output,
    };

    let bytes_opt = if let Some(b) = preloaded_bytes {
        Some(b)
    } else if watched {
        match workspace_cache::global().read_or_probe_for_search(path, text_mode)? {
            SearchReadResult::SkipBinary => return Ok(None),
            SearchReadResult::Bytes(b) => Some(b),
            SearchReadResult::StreamFromDisk => None,
        }
    } else {
        None
    };

    if let Some(bytes) = bytes_opt {
        let use_fb = encoding_mode == EncodingMode::Auto
            && fallback_enc.is_some_and(|fb| {
                probe_needs_fallback(
                    &bytes[..bytes.len().min(FALLBACK_PROBE_BYTES)],
                    bytes.len() <= FALLBACK_PROBE_BYTES,
                    fb,
                    text_mode,
                )
            });
        let can_fast_reject = !is_explicit
            && !invert_match
            && !use_fb
            && !matches!(encoding_mode, EncodingMode::Explicit(_))
            && !bytes.starts_with(b"\xEF\xBB\xBF")
            && !(encoding_mode.bom_sniffing()
                && (bytes.starts_with(b"\xFF\xFE") || bytes.starts_with(b"\xFE\xFF")));
        if can_fast_reject && !matcher.is_match(&bytes).unwrap_or(true) {
            return Ok(zero_count_line());
        }
        let s = if use_fb {
            fallback_searcher.unwrap_or(active_searcher)
        } else {
            active_searcher
        };
        s.search_slice(matcher, &bytes, &mut sink)?;
    } else {
        let use_fb = encoding_mode == EncodingMode::Auto
            && fallback_enc.is_some_and(|fb| file_needs_fallback(path, fb, text_mode));
        let s = if use_fb {
            fallback_searcher.unwrap_or(active_searcher)
        } else {
            active_searcher
        };
        s.search_path(matcher, path, &mut sink)?;
    }

    let count = sink.count;
    let binary_offset = sink.binary_offset;
    if count == 0 {
        return Ok(zero_count_line());
    }
    if count > 0 {
        if files_with_matches {
            file_out = format!("{display}\n");
        } else if count_only {
            file_out = format_count_line(display, count, show_prefix);
        } else if !text_mode && is_explicit {
            if let Some(off) = binary_offset {
                file_out = if show_prefix {
                    format!("{display}: binary file matches (found \"\\0\" byte around offset {off})\n")
                } else {
                    format!("binary file matches (found \"\\0\" byte around offset {off})\n")
                };
            }
        }
        if !file_out.is_empty() {
            return Ok(Some(file_out));
        }
    }
    Ok(None)
}

pub(super) fn run_search_sync(
    is_rg: bool,
    args: &[String],
    cwd: &Path,
    has_stdin: bool,
    stdin: Option<&mut ShellPipeReader>,
    env: Option<&HashMap<OsString, OsString>>,
    ctx: &ExecCtx,
) -> Result<(i32, String, String), (i32, String)> {
    let stats = &ctx.stats;
    let cmd_name = if is_rg { "rg" } else { "grep" };
    let specs = if is_rg { RG_FLAGS } else { GREP_FLAGS };
    let parsed = PosixArgParser::parse(cmd_name, specs, args, ParseOptions::default())
        .map_err(|e| (2, e))?;

    let case_mode = match parsed.last_of(&["ignore_case", "case_sensitive", "smart_case"]) {
        Some("ignore_case") => CaseMode::Insensitive,
        Some("smart_case") => CaseMode::Smart,
        _ => CaseMode::Sensitive,
    };
    let fixed_strings = parsed.has("fixed_strings");
    // GNU `grep` defaults to POSIX basic regex syntax (`-G`); `-E`, `-F`,
    // and `rg` keep extended / literal syntax untouched.
    let basic_regexp = !is_rg && !fixed_strings && !parsed.has("extended_regexp");
    let word_regexp = parsed.has("word_regexp");
    let invert_match = parsed.has("invert_match");
    let show_line_numbers = match parsed.last_of(&["line_number", "no_line_number"]) {
        Some("line_number") => Some(true),
        Some("no_line_number") => Some(false),
        _ => None,
    };
    let files_with_matches = parsed.has("files_with_matches");
    let count_only = parsed.has("count");
    let per_pattern_counts = parsed.has("counts");
    let files_mode = parsed.has("files");
    let quiet = parsed.has("quiet");
    let no_messages = parsed.has("no_messages");
    let only_matching = parsed.has("only_matching");
    let line_regexp = parsed.has("line_regexp");
    let line_output = LineOutput {
        // `-M 0` means "no limit", as in ripgrep.
        max_columns: parsed.last_usize("max_columns").filter(|&n| n > 0),
        keep_eol: !is_rg,
    };
    let text_mode = parsed.last_of(&["text", "ignore_binary"]) == Some("text");
    let encoding_mode = if let Some(enc_name) = parsed.last_str("encoding") {
        resolve_encoding_mode(enc_name).map_err(|e| (2, format!("{cmd_name}: {e}")))?
    } else {
        EncodingMode::Auto
    };
    let hidden = if is_rg {
        parsed.has("hidden")
    } else {
        true
    };
    let no_ignore = if is_rg {
        parsed.has("no_ignore")
    } else {
        true
    };
    let force_heading = match parsed.last_of(&["with_filename", "no_filename"]) {
        Some("with_filename") => Some(true),
        Some("no_filename") => Some(false),
        _ => None,
    };
    let max_count = parsed.last_u64("max_count");
    let max_depth = parsed.last_usize("max_depth");
    let mut before_ctx: usize = 0;
    let mut after_ctx: usize = 0;
    for (id, val) in parsed.occurrences() {
        match (id, val) {
            ("before_context", ParsedValue::Usize(n)) => before_ctx = *n,
            ("after_context", ParsedValue::Usize(n)) => after_ctx = *n,
            ("context", ParsedValue::Usize(n)) => {
                before_ctx = *n;
                after_ctx = *n;
            }
            _ => {}
        }
    }
    let mut globs: Vec<String> = parsed
        .strs("glob")
        .into_iter()
        .map(str::to_string)
        .collect();
    // GNU `grep --exclude-dir=GLOB` skips directories whose base name matches. As an override
    // glob it can only ever exclude (`!GLOB/`), so it never adds a whitelist of its own and a
    // `-g` whitelist next to it keeps working.
    for dir_glob in parsed.strs("exclude_dir") {
        let name = dir_glob.trim_end_matches(['/', '\\']);
        if !name.is_empty() {
            globs.push(format!("!{name}/"));
        }
    }
    // `--include` / `--exclude` are base-name rules with their own "last match wins" order,
    // which override globs cannot express: they are kept apart from `-g` on purpose.
    let mut name_rules: Vec<(bool, glob::Pattern)> = Vec::new();
    for (id, val) in parsed.occurrences() {
        let include = match id {
            "include" => true,
            "exclude" => false,
            _ => continue,
        };
        let ParsedValue::Str(raw) = val else { continue };
        let pat = glob::Pattern::new(raw)
            .map_err(|e| (2, format!("{cmd_name}: invalid --{id} glob '{raw}': {e}")))?;
        name_rules.push((include, pat));
    }
    let name_filter = (!name_rules.is_empty()).then_some(NameFilter { rules: name_rules });
    let mut type_names: Vec<String> = parsed
        .strs("type")
        .into_iter()
        .map(str::to_string)
        .collect();
    for t in parsed.strs("type_not") {
        type_names.push(format!("!{t}"));
    }
    let types = build_file_types(&parsed.strs("type_add"), &type_names)
        .map_err(|e| (2, format!("{cmd_name}: {e}")))?;
    let mut patterns: Vec<String> = parsed
        .strs("regexp")
        .into_iter()
        .map(str::to_string)
        .collect();
    let positional = parsed.into_positionals();

    let mut pos_iter = positional.into_iter();
    if !files_mode && patterns.is_empty() {
        let pat = pos_iter
            .next()
            .ok_or_else(|| (2, format!("{cmd_name}: missing search pattern")))?;
        patterns.push(pat);
    }
    let translated_patterns: Vec<String>;
    let matcher_patterns: &[String] = if basic_regexp {
        translated_patterns = patterns.iter().map(|p| basic_regex_to_rust(p)).collect();
        &translated_patterns
    } else {
        &patterns
    };
    let path_args: Vec<String> = pos_iter.collect();
    // `/dev/null` / `NUL` operands are virtual empty files: never resolved
    // against cwd/`--root` (which would report `No such file`) and never walked.
    let (null_operands, real_path_args): (Vec<String>, Vec<String>) = path_args
        .iter()
        .cloned()
        .partition(|p| is_null_device(p));

    let path_error_code = if is_rg { 2 } else { 1 };
    if files_mode {
        let roots: Vec<PathBuf> = if path_args.is_empty() {
            vec![ctx
                .resolve_path(cwd, ".", PathAccess::Read)
                .map_err(|m| (path_error_code, m))?]
        } else {
            path_args
                .iter()
                .map(|p| {
                    ctx.resolve_path(cwd, p, PathAccess::Read)
                        .map_err(|m| (path_error_code, m))
                })
                .collect::<Result<Vec<_>, _>>()?
        }
        .into_iter()
        .map(|p| if p.is_dir() { canonicalize_clean(&p).unwrap_or(p) } else { p })
        .collect();
        return run_rg_files(&roots, cwd, hidden, no_ignore, max_depth, &globs, &types, ctx);
    }

    let roots: Vec<PathBuf> = if path_args.is_empty() && has_stdin {
        Vec::new()
    } else if path_args.is_empty() {
        vec![ctx
            .resolve_path(cwd, ".", PathAccess::Read)
            .map_err(|m| (path_error_code, m))?]
    } else {
        real_path_args
            .iter()
            .map(|p| {
                ctx.resolve_path(cwd, p, PathAccess::Read)
                    .map_err(|m| (path_error_code, m))
            })
            .collect::<Result<Vec<_>, _>>()?
    }
    .into_iter()
    .map(|p| if p.is_dir() { canonicalize_clean(&p).unwrap_or(p) } else { p })
    .collect();

    let fallback_enc = if encoding_mode == EncodingMode::Auto {
        fallback_encoding_from_env_map(env)
    } else {
        None
    };

    if per_pattern_counts {
        return run_rg_counts(
            cwd,
            &roots,
            &patterns,
            matcher_patterns,
            fixed_strings,
            case_mode,
            word_regexp,
            line_regexp,
            hidden,
            no_ignore,
            text_mode,
            encoding_mode,
            fallback_enc,
            no_messages,
            max_depth,
            &globs,
            &types,
            name_filter.as_ref(),
            has_stdin && path_args.is_empty(),
            stdin,
            ctx,
        );
    }

    let mut builder = RegexMatcherBuilder::new();
    builder.fixed_strings(fixed_strings);
    builder.crlf(true);
    // Enable `(?m)` so `^` and `$` match every line boundary rather than whole-buffer ends.
    builder.multi_line(true);
    case_mode.apply(&mut builder);
    if word_regexp {
        builder.word(true);
    }
    if line_regexp {
        // `-x`: each pattern must cover the whole line; with CRLF mode on, the line ends
        // before `\r\n` as well as before `\n`.
        builder.whole_line(true);
    }
    let matcher = builder.build_many(matcher_patterns).map_err(|e| {
        (
            2,
            invalid_pattern_message(&format!("{cmd_name}: invalid pattern"), &e, fixed_strings),
        )
    })?;

    let explicit_grep_enc = match encoding_mode {
        EncodingMode::Explicit(enc) => to_grep_encoding(enc),
        EncodingMode::Auto | EncodingMode::None => None,
    };
    let bom_sniffing = encoding_mode.bom_sniffing();

    // Piped stdin search when no path arguments are given and stdin is connected
    if path_args.is_empty() && has_stdin {
        let mut buf = Vec::new();
        if let Some(stdin) = stdin {
            stdin
                .clone()
                .pipe_to(&mut buf)
                .map_err(|e| (2, format!("{cmd_name}: stdin read error: {e}")))?;
        }
        let line_nums = show_line_numbers.unwrap_or(false);
        let bin_det = if text_mode {
            BinaryDetection::none()
        } else {
            BinaryDetection::convert(b'\x00')
        };
        let use_fb = encoding_mode == EncodingMode::Auto
            && fallback_enc.is_some_and(|fb| {
                probe_needs_fallback(
                    &buf[..buf.len().min(FALLBACK_PROBE_BYTES)],
                    buf.len() <= FALLBACK_PROBE_BYTES,
                    fb,
                    text_mode,
                )
            });
        let searcher_enc = if use_fb {
            fallback_enc.and_then(to_grep_encoding)
        } else {
            explicit_grep_enc
        };
        let mut searcher = build_searcher(
            bin_det,
            invert_match,
            before_ctx,
            after_ctx,
            max_count,
            searcher_enc,
            if use_fb { false } else { bom_sniffing },
        );
        let (match_count, mut out, binary_offset) = search_slice_matches(
            &mut searcher,
            &matcher,
            &buf,
            invert_match,
            only_matching,
            quiet,
            count_only,
            files_with_matches,
            line_nums,
            None,
            line_output,
        )
        .map_err(|e| (2, format!("{cmd_name}: {e}")))?;
        if quiet {
            return Ok((if match_count > 0 { 0 } else { 1 }, String::new(), String::new()));
        }
        if files_with_matches && match_count > 0 {
            out = "(standard input)\n".to_string();
        } else if count_only {
            out = format!("{match_count}\n");
        } else if !text_mode && match_count > 0 {
            if let Some(off) = binary_offset {
                out = format!("binary file matches (found \"\\0\" byte around offset {off})\n");
            }
        }
        return Ok((if match_count > 0 { 0 } else { 1 }, out, String::new()));
    }

    if !is_rg && path_args.is_empty() {
        return Err((2, "grep: no input paths or stdin provided".to_string()));
    }

    let single_file = roots.len() + null_operands.len() == 1
        && roots.first().is_none_or(|r| r.is_file());
    let show_prefix = force_heading.unwrap_or(!single_file);
    let line_nums = show_line_numbers.unwrap_or(is_rg);

    let walk_cfg = WalkConfig {
        roots: &roots,
        cwd,
        standard_filters: is_rg,
        hidden,
        no_ignore,
        max_depth,
        globs: &globs,
        types: &types,
        name_filter: name_filter.as_ref(),
    };
    let ov_base = WorkspaceWalk::override_base(&roots, cwd);
    let ov = WorkspaceWalk::compile_overrides(ov_base, &globs).map_err(|e| (2, e))?;

    let results: Mutex<Vec<(String, String)>> = Mutex::new(Vec::new());
    let search_errors: Mutex<Vec<String>> = Mutex::new(Vec::new());
    let found_any = AtomicBool::new(false);
    let explicit_files: HashSet<PathBuf> = roots.iter().filter(|r| r.is_file()).cloned().collect();

    struct SearchWorkerState {
        local: Vec<(String, String)>,
        local_errs: Vec<String>,
        walk_searcher: grep_searcher::Searcher,
        explicit_searcher: Option<grep_searcher::Searcher>,
        fallback_walk_searcher: Option<grep_searcher::Searcher>,
    }

    let visit_outcome = WorkspaceWalk::visit_entries_parallel(
        &walk_cfg,
        ctx,
        ov.as_ref(),
        !quiet,
        true,
        true,
        || {
            let walk_bin_det = if text_mode {
                BinaryDetection::none()
            } else {
                BinaryDetection::quit(b'\x00')
            };
            let walk_searcher = build_searcher(
                walk_bin_det.clone(),
                invert_match,
                before_ctx,
                after_ctx,
                max_count,
                explicit_grep_enc.clone(),
                bom_sniffing,
            );
            let explicit_searcher = if !text_mode && !explicit_files.is_empty() {
                Some(build_searcher(
                    BinaryDetection::convert(b'\x00'),
                    invert_match,
                    before_ctx,
                    after_ctx,
                    max_count,
                    explicit_grep_enc.clone(),
                    bom_sniffing,
                ))
            } else {
                None
            };
            let fallback_walk_searcher = if encoding_mode == EncodingMode::Auto {
                fallback_enc.and_then(to_grep_encoding).map(|ge| {
                    build_searcher(
                        walk_bin_det,
                        invert_match,
                        before_ctx,
                        after_ctx,
                        max_count,
                        Some(ge),
                        false,
                    )
                })
            } else {
                None
            };
            SearchWorkerState {
                local: Vec::new(),
                local_errs: Vec::new(),
                walk_searcher,
                explicit_searcher,
                fallback_walk_searcher,
            }
        },
        |ws, entry, preloaded| {
            if quiet && found_any.load(Ordering::Relaxed) {
                return;
            }
            let is_explicit = explicit_files.contains(entry.abs_path);
            let active_searcher = if !text_mode && is_explicit {
                ws.explicit_searcher.as_mut().unwrap_or(&mut ws.walk_searcher)
            } else {
                &mut ws.walk_searcher
            };
            match search_one_file(
                entry.abs_path,
                &entry.rel_path,
                preloaded,
                is_explicit,
                entry.watched,
                &matcher,
                active_searcher,
                ws.fallback_walk_searcher.as_mut(),
                invert_match,
                only_matching,
                quiet,
                count_only,
                files_with_matches,
                show_prefix,
                line_nums,
                text_mode,
                encoding_mode,
                fallback_enc,
                &found_any,
                &stats.abort_flag,
                !is_rg,
                line_output,
            ) {
                Ok(Some(chunk)) => ws.local.push((entry.rel_path.to_string(), chunk)),
                Ok(None) => {}
                Err(err) => {
                    // GNU grep reports unreadable files too (exit 2 unless a
                    // match was found under `-q`).
                    ws.local_errs
                        .push(format!("{cmd_name}: {}: {err}\n", entry.rel_path));
                }
            }
        },
        |mut ws| {
            if !ws.local.is_empty() {
                if let Ok(mut g) = results.lock() {
                    g.append(&mut ws.local);
                }
            }
            if !ws.local_errs.is_empty() {
                if let Ok(mut g) = search_errors.lock() {
                    g.append(&mut ws.local_errs);
                }
            }
        },
    )
    .map_err(|e| (2, e))?;

    if visit_outcome.aborted || stats.abort_flag.load(Ordering::Relaxed) {
        return Ok((124, String::new(), String::new()));
    }

    let mut err_out = String::new();
    let mut had_io_error = !visit_outcome.errors.is_empty();
    for e in visit_outcome.errors {
        if !no_messages {
            err_out.push_str(&format!("{cmd_name}: {e}\n"));
        }
    }
    if let Ok(g) = search_errors.lock() {
        if !g.is_empty() {
            had_io_error = true;
            if !no_messages {
                for e in g.iter() {
                    err_out.push_str(e);
                }
            }
        }
    }
    // Real I/O errors (missing file, unreadable path) exit 2 for both grep
    // and rg; `-q` with a match still exits 0.
    let code = search_exit_code(found_any.load(Ordering::Relaxed), quiet, had_io_error);
    if quiet {
        let err_out = if is_rg { err_out } else { String::new() };
        return Ok((code, String::new(), err_out));
    }

    let mut collected = results.into_inner().map_err(|_| (2, "lock poisoned".to_string()))?;
    // Null-device operands are empty files: only GNU `grep -c` reports them (`NUL:0`).
    if !is_rg && count_only && !files_with_matches {
        for raw in &null_operands {
            collected.push((raw.clone(), format_count_line(raw, 0, show_prefix)));
        }
    }
    collected.sort_by(|a, b| a.0.cmp(&b.0));
    let total_len: usize = collected.iter().map(|(_, chunk)| chunk.len()).sum();
    let mut out = String::with_capacity(total_len);
    for (_, chunk) in collected {
        out.push_str(&chunk);
    }

    Ok((code, out, err_out))
}

#[cfg(test)]
#[allow(clippy::too_many_arguments)]
pub(super) fn search_cached_tree(
    is_rg: bool,
    entries: &[CachedFileEntry],
    cwd: &Path,
    matcher: &grep_regex::RegexMatcher,
    types: &[String],
    globs: &[String],
    invert_match: bool,
    only_matching: bool,
    quiet: bool,
    count_only: bool,
    files_with_matches: bool,
    show_prefix: bool,
    line_nums: bool,
    text_mode: bool,
    encoding_mode: EncodingMode,
    fallback_enc: Option<&'static encoding_rs::Encoding>,
    before_ctx: usize,
    after_ctx: usize,
    max_count: Option<u64>,
    ctx: &ExecCtx,
) -> Result<(i32, String, String), (i32, String)> {
    if ctx.stats.abort_flag.load(Ordering::Relaxed) {
        return Ok((124, String::new(), String::new()));
    }
    if entries.is_empty() {
        return Ok((1, String::new(), String::new()));
    }
    let ov = WorkspaceWalk::compile_overrides(cwd, globs).map_err(|e| (2, e))?;
    const STEAL_CHUNK: usize = 16;
    let _permit = WalkPermit::acquire();
    let workers = _permit.threads().min(entries.len()).max(1);
    let next_idx = AtomicUsize::new(0);
    let found_any = AtomicBool::new(false);
    let shard_results = Mutex::new(Vec::<(String, String)>::new());
    let explicit_grep_enc = match encoding_mode {
        EncodingMode::Explicit(enc) => to_grep_encoding(enc),
        EncodingMode::Auto | EncodingMode::None => None,
    };
    let bom_sniffing = encoding_mode.bom_sniffing();
    let errors = Mutex::new(Vec::<String>::new());

    std::thread::scope(|s| {
        for _ in 0..workers {
            let found_any_ref = &found_any;
            let shard_results_ref = &shard_results;
            let explicit_grep_enc_worker = explicit_grep_enc.clone();
            let errors = &errors;
            let ov_ref = ov.as_ref();
            let next_ref = &next_idx;
            s.spawn(move || {
                let mut local = Vec::new();
                let bin_det = if text_mode {
                    BinaryDetection::none()
                } else {
                    BinaryDetection::quit(b'\x00')
                };
                let mut searcher = build_searcher(
                    bin_det.clone(),
                    invert_match,
                    before_ctx,
                    after_ctx,
                    max_count,
                    explicit_grep_enc_worker,
                    bom_sniffing,
                );
                let mut fallback_searcher = if encoding_mode == EncodingMode::Auto {
                    fallback_enc.and_then(to_grep_encoding).map(|ge| {
                        build_searcher(
                            bin_det,
                            invert_match,
                            before_ctx,
                            after_ctx,
                            max_count,
                            Some(ge),
                            false,
                        )
                    })
                } else {
                    None
                };
                loop {
                    let start = next_ref.fetch_add(STEAL_CHUNK, Ordering::Relaxed);
                    if start >= entries.len() {
                        break;
                    }
                    let end = (start + STEAL_CHUNK).min(entries.len());
                    for e in &entries[start..end] {
                        if ctx.stats.abort_flag.load(Ordering::Relaxed)
                            || (quiet && found_any_ref.load(Ordering::Relaxed))
                        {
                            break;
                        }
                        if !e.is_file {
                            continue;
                        }
                        if ctx.root.is_some()
                            && e.is_symlink
                            && ctx
                                .resolve_path(cwd, &e.abs_path.to_string_lossy(), PathAccess::Read)
                                .is_err()
                        {
                            continue;
                        }
                        if !matches_types(&e.ext_lower, types) {
                            continue;
                        }
                        if let Some(ov_r) = ov_ref {
                            if !WorkspaceWalk::override_allows(ov_r, &e.abs_path, e.is_dir) {
                                continue;
                            }
                        }
                        let display = format_path_display(cwd, &e.abs_path);
                        match search_one_file(
                            &e.abs_path,
                            &display,
                            None,
                            false,
                            true,
                            matcher,
                            &mut searcher,
                            fallback_searcher.as_mut(),
                            invert_match,
                            only_matching,
                            quiet,
                            count_only,
                            files_with_matches,
                            show_prefix,
                            line_nums,
                            text_mode,
                            encoding_mode,
                            fallback_enc,
                            found_any_ref,
                            &ctx.stats.abort_flag,
                            !is_rg,
                            LineOutput {
                                max_columns: None,
                                keep_eol: !is_rg,
                            },
                        ) {
                            Ok(Some(chunk_out)) => local.push((display, chunk_out)),
                            Ok(None) => {}
                            Err(err) => {
                                if is_rg {
                                    if let Ok(mut errors) = errors.lock() {
                                        errors.push(format!("rg: {display}: {err}\n"));
                                    }
                                }
                            }
                        }
                    }
                    if ctx.stats.abort_flag.load(Ordering::Relaxed)
                        || (quiet && found_any_ref.load(Ordering::Relaxed))
                    {
                        break;
                    }
                }
                if !local.is_empty() {
                    if let Ok(mut g) = shard_results_ref.lock() {
                        g.extend(local);
                    }
                }
            });
        }
    });

    if ctx.stats.abort_flag.load(Ordering::Relaxed) {
        return Ok((124, String::new(), String::new()));
    }
    let err_out = errors.into_inner().map_err(|_| (2, "lock poisoned".to_string()))?.concat();
    let code = search_exit_code(found_any.load(Ordering::Relaxed), quiet, !err_out.is_empty());
    if quiet {
        return Ok((code, String::new(), err_out));
    }
    let mut matched_pairs = shard_results.into_inner().unwrap_or_default();
    matched_pairs.sort_by(|a, b| a.0.cmp(&b.0));
    let total_len: usize = matched_pairs.iter().map(|(_, chunk)| chunk.len()).sum();
    let mut out = String::with_capacity(total_len);
    for (_, chunk) in matched_pairs {
        out.push_str(&chunk);
    }
    Ok((code, out, err_out))
}

#[allow(clippy::too_many_arguments)]
fn run_rg_counts(
    cwd: &Path,
    roots: &[PathBuf],
    patterns: &[String],
    matcher_patterns: &[String],
    fixed_strings: bool,
    case_mode: CaseMode,
    word_regexp: bool,
    line_regexp: bool,
    hidden: bool,
    no_ignore: bool,
    text_mode: bool,
    encoding_mode: EncodingMode,
    fallback_enc: Option<&'static encoding_rs::Encoding>,
    no_messages: bool,
    max_depth: Option<usize>,
    globs: &[String],
    types: &FileTypes,
    name_filter: Option<&NameFilter>,
    has_stdin: bool,
    stdin: Option<&mut ShellPipeReader>,
    ctx: &ExecCtx,
) -> Result<(i32, String, String), (i32, String)> {
    let mut counts = vec![0usize; patterns.len()];
    let all_lower = !patterns.iter().any(|p| p.chars().any(|c| c.is_uppercase()));
    let all_has_upper = patterns.iter().all(|p| p.chars().any(|c| c.is_uppercase()));
    let ac_ci = match case_mode {
        CaseMode::Insensitive => Some(true),
        CaseMode::Smart => {
            if all_lower {
                Some(true)
            } else if all_has_upper {
                Some(false)
            } else {
                None
            }
        }
        CaseMode::Sensitive => Some(false),
    };
    let all_ascii = patterns.iter().all(|p| p.is_ascii());
    // The Aho-Corasick fast path counts substring hits, so `-w` and `-x` (which constrain what
    // surrounds the hit) go through the regex matchers instead.
    let use_ac = fixed_strings
        && !word_regexp
        && !line_regexp
        && ac_ci.is_some()
        && (ac_ci == Some(false) || all_ascii);
    let ac = if use_ac {
        let ci = ac_ci.unwrap();
        Some(
            AhoCorasick::builder()
                .ascii_case_insensitive(ci)
                .build(patterns)
                .map_err(|e| (2, format!("rg: {e}")))?,
        )
    } else {
        None
    };
    let matchers: Vec<grep_regex::RegexMatcher> = if ac.is_none() {
        patterns
            .iter()
            .zip(matcher_patterns)
            .map(|(original, pattern)| {
                let mut b = RegexMatcherBuilder::new();
                b.fixed_strings(fixed_strings);
                case_mode.apply(&mut b);
                if word_regexp {
                    b.word(true);
                }
                if line_regexp {
                    b.whole_line(true);
                }
                b.build(pattern).map_err(|e| {
                    let what = format!("rg: invalid pattern '{original}'");
                    (2, invalid_pattern_message(&what, &e, fixed_strings))
                })
            })
            .collect::<Result<Vec<_>, _>>()?
    } else {
        Vec::new()
    };

    let count_line = |raw_line: &[u8], acc: &mut [usize], seen: &mut [bool]| {
        let line = trim_crlf_bytes(raw_line);
        if let Some(ref automaton) = ac {
            seen.fill(false);
            for m in automaton.find_overlapping_iter(line) {
                let pid = m.pattern().as_usize();
                if !seen[pid] {
                    seen[pid] = true;
                    acc[pid] += 1;
                }
            }
        } else {
            for (idx, rm) in matchers.iter().enumerate() {
                if rm.is_match(line).unwrap_or(false) {
                    acc[idx] += 1;
                }
            }
        }
    };

    let mut err_out = String::new();
    if roots.is_empty() && has_stdin {
        if let Some(stdin) = stdin {
            let mut seen = vec![false; patterns.len()];
            for_each_decoded_line(
                PipeReaderAdapter(stdin.clone()),
                encoding_mode,
                fallback_enc,
                text_mode,
                |line| count_line(line, &mut counts, &mut seen),
            )
            .map_err(|e| (2, format!("rg: {e}")))?;
        }
    } else if !roots.is_empty() {
        let walk_cfg = WalkConfig {
            roots,
            cwd,
            standard_filters: true,
            hidden,
            no_ignore,
            max_depth,
            globs,
            types,
            name_filter,
        };
        let ov_base = WorkspaceWalk::override_base(roots, cwd);
        let ov = WorkspaceWalk::compile_overrides(ov_base, globs).map_err(|e| (2, e))?;
        let total_acc = Mutex::new(vec![0usize; patterns.len()]);
        let read_errors = Mutex::new(Vec::<String>::new());
        let n_pats = patterns.len();

        struct CountsWorkerState {
            local: Vec<usize>,
            seen: Vec<bool>,
            local_errs: Vec<String>,
        }

        let visit_outcome = WorkspaceWalk::visit_entries_parallel(
            &walk_cfg,
            ctx,
            ov.as_ref(),
            true,
            true,
            true,
            || CountsWorkerState {
                local: vec![0usize; n_pats],
                seen: vec![false; n_pats],
                local_errs: Vec::new(),
            },
            |ws, entry, preloaded| {
                let bytes_res = if let Some(b) = preloaded {
                    Ok(SearchReadResult::Bytes(b))
                } else if entry.watched {
                    workspace_cache::global().read_or_probe_for_search(entry.abs_path, text_mode)
                } else {
                    Ok(SearchReadResult::StreamFromDisk)
                };
                let res = match bytes_res {
                    Ok(SearchReadResult::SkipBinary) => Ok(()),
                    Ok(SearchReadResult::Bytes(bytes)) => {
                        for_each_decoded_slice_line(
                            &bytes,
                            encoding_mode,
                            fallback_enc,
                            text_mode,
                            |line| count_line(line, &mut ws.local, &mut ws.seen),
                        );
                        Ok(())
                    }
                    Ok(SearchReadResult::StreamFromDisk) => File::open(entry.abs_path).and_then(|file| {
                        for_each_decoded_line(
                            file,
                            encoding_mode,
                            fallback_enc,
                            text_mode,
                            |line| count_line(line, &mut ws.local, &mut ws.seen),
                        )
                    }),
                    Err(err) => Err(err),
                };
                if let Err(err) = res {
                    ws.local_errs
                        .push(format!("rg: {}: {err}\n", entry.rel_path));
                }
            },
            |mut ws| {
                if let Ok(mut g) = total_acc.lock() {
                    for (dst, src) in g.iter_mut().zip(ws.local.iter()) {
                        *dst += *src;
                    }
                }
                if !ws.local_errs.is_empty() {
                    if let Ok(mut g) = read_errors.lock() {
                        g.append(&mut ws.local_errs);
                    }
                }
            },
        )
        .map_err(|e| (2, e))?;

        if visit_outcome.aborted || ctx.stats.abort_flag.load(Ordering::Relaxed) {
            return Ok((124, String::new(), String::new()));
        }
        counts = total_acc.into_inner().unwrap_or(counts);
        let mut had_io_error = !visit_outcome.errors.is_empty();
        for e in visit_outcome.errors {
            if !no_messages {
                err_out.push_str(&format!("rg: {e}\n"));
            }
        }
        let errs = read_errors.into_inner().unwrap_or_default();
        if !errs.is_empty() {
            had_io_error = true;
            if !no_messages {
                for e in errs {
                    err_out.push_str(&e);
                }
            }
        }
        if ctx.stats.abort_flag.load(Ordering::Relaxed) {
            return Ok((124, String::new(), String::new()));
        }

        let mut out = String::new();
        let any = counts.iter().any(|&c| c > 0);
        for (pat, c) in patterns.iter().zip(counts.iter()) {
            out.push_str(&format!("{pat}\t{c}\n"));
        }
        return Ok((search_exit_code(any, false, had_io_error), out, err_out));
    }

    if ctx.stats.abort_flag.load(Ordering::Relaxed) {
        return Ok((124, String::new(), String::new()));
    }

    let mut out = String::new();
    let any = counts.iter().any(|&c| c > 0);
    for (pat, c) in patterns.iter().zip(counts.iter()) {
        out.push_str(&format!("{pat}\t{c}\n"));
    }
    Ok((search_exit_code(any, false, !err_out.is_empty()), out, err_out))
}

#[allow(clippy::too_many_arguments)]
fn run_rg_files(
    roots: &[PathBuf],
    cwd: &Path,
    hidden: bool,
    no_ignore: bool,
    max_depth: Option<usize>,
    globs: &[String],
    types: &FileTypes,
    ctx: &ExecCtx,
) -> Result<(i32, String, String), (i32, String)> {
    let walk_cfg = WalkConfig {
        roots,
        cwd,
        standard_filters: true,
        hidden,
        no_ignore,
        max_depth,
        globs,
        types,
        name_filter: None,
    };
    let outcome = WorkspaceWalk::collect_files(&walk_cfg, ctx, true, true).map_err(|e| (2, e))?;
    if outcome.aborted {
        return Ok((124, String::new(), String::new()));
    }
    let mut err_out = String::new();
    for e in outcome.errors {
        err_out.push_str(&format!("rg: {e}\n"));
    }
    let mut list: Vec<String> = outcome.files.into_iter().map(|f| f.rel_path).collect();
    list.sort();
    emit_skipped_hint(&ctx.stats, outcome.skipped_ignored, "--hidden --no-ignore");
    let code = search_exit_code(!list.is_empty(), false, !err_out.is_empty());
    let mut out = list.join("\n");
    if !out.is_empty() {
        out.push('\n');
    }
    Ok((code, out, err_out))
}

// ============================================================================
// Shared date / age parser (`fd --changed-within`, `find -newermt`)
// ============================================================================

/// A calendar date and wall-clock time exactly as written, not yet tied to a time zone.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct CivilTime {
    year: i64,
    month: u32,
    day: u32,
    hour: u32,
    minute: u32,
    second: u32,
}

fn is_leap_year(year: i64) -> bool {
    (year % 4 == 0 && year % 100 != 0) || year % 400 == 0
}

/// Number of days in `month` (1-12) of `year`; 0 for a month that does not exist.
fn days_in_month(year: i64, month: u32) -> u32 {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if is_leap_year(year) => 29,
        2 => 28,
        _ => 0,
    }
}

impl CivilTime {
    /// Seconds since 1970-01-01T00:00:00 when the fields are read as UTC (Howard Hinnant's
    /// days-from-civil algorithm; exact for every Gregorian date).
    fn unix_secs_as_utc(&self) -> i64 {
        let y = if self.month <= 2 {
            self.year - 1
        } else {
            self.year
        };
        let era = y.div_euclid(400);
        let year_of_era = y.rem_euclid(400);
        // March is month 0 of the shifted year, so the leap day comes last.
        let shifted_month = (i64::from(self.month) + 9) % 12;
        let day_of_year = (153 * shifted_month + 2) / 5 + i64::from(self.day) - 1;
        let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
        let days = era * 146_097 + day_of_era - 719_468;
        days * 86_400
            + i64::from(self.hour) * 3_600
            + i64::from(self.minute) * 60
            + i64::from(self.second)
    }

    /// Rejects dates and times that do not exist (`2023-02-29`, month 13, `24:00`). Years are
    /// limited to 1601-9999, the range Windows file times and four-digit years share.
    fn validate(&self) -> Result<(), String> {
        let Self {
            year,
            month,
            day,
            hour,
            minute,
            second,
        } = *self;
        if !(1601..=9999).contains(&year) {
            return Err(format!("year {year} is outside 1601-9999"));
        }
        if !(1..=12).contains(&month) {
            return Err(format!("month {month:02} does not exist"));
        }
        if day == 0 || day > days_in_month(year, month) {
            return Err(format!("{year}-{month:02} has no day {day:02}"));
        }
        if hour > 23 || minute > 59 || second > 59 {
            return Err(format!(
                "{hour:02}:{minute:02}:{second:02} is not a time of day"
            ));
        }
        Ok(())
    }
}

/// Reads exactly `n` ASCII digits from the front of `s`.
fn take_digits(s: &str, n: usize) -> Option<(u32, &str)> {
    let head = s.get(..n)?;
    if !head.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    Some((head.parse().ok()?, &s[n..]))
}

/// Parses a UTC offset written as `+HH:MM`, `-HH:MM`, `+HHMM` or `+HH` into seconds east of UTC.
fn parse_utc_offset(s: &str) -> Option<i64> {
    let (sign, body) = match s.as_bytes().first()? {
        b'+' => (1, &s[1..]),
        b'-' => (-1, &s[1..]),
        _ => return None,
    };
    let (hours, rest) = take_digits(body, 2)?;
    let rest = rest.strip_prefix(':').unwrap_or(rest);
    let minutes = if rest.is_empty() {
        0
    } else {
        let (minutes, tail) = take_digits(rest, 2)?;
        if !tail.is_empty() {
            return None;
        }
        minutes
    };
    // Real zones span UTC-12:00 to UTC+14:00.
    (hours <= 14 && minutes <= 59)
        .then(|| sign * (i64::from(hours) * 3_600 + i64::from(minutes) * 60))
}

/// Parses `YYYY-MM-DD`, optionally followed by `T` (or one space) and `HH:MM[:SS[.fraction]]`,
/// optionally followed by `Z` or a numeric UTC offset. Returns the validated fields and the
/// offset in seconds east of UTC; `None` means "local time". A fraction of a second is
/// accepted and dropped.
fn parse_civil_time(s: &str) -> Result<(CivilTime, Option<i64>), String> {
    let shape = || {
        format!(
            "invalid date '{s}' (expected YYYY-MM-DD, optionally followed by HH:MM[:SS] and Z or +HH:MM)"
        )
    };
    let (year, rest) = take_digits(s, 4).ok_or_else(shape)?;
    let rest = rest.strip_prefix('-').ok_or_else(shape)?;
    let (month, rest) = take_digits(rest, 2).ok_or_else(shape)?;
    let rest = rest.strip_prefix('-').ok_or_else(shape)?;
    let (day, mut rest) = take_digits(rest, 2).ok_or_else(shape)?;
    let (mut hour, mut minute, mut second) = (0, 0, 0);
    if let Some(time) = rest.strip_prefix(['T', 't', ' ']) {
        let (h, after) = take_digits(time, 2).ok_or_else(shape)?;
        let after = after.strip_prefix(':').ok_or_else(shape)?;
        let (m, mut after) = take_digits(after, 2).ok_or_else(shape)?;
        (hour, minute) = (h, m);
        if let Some(secs) = after.strip_prefix(':') {
            let (sec, tail) = take_digits(secs, 2).ok_or_else(shape)?;
            second = sec;
            after = tail;
            if let Some(fraction) = after.strip_prefix('.') {
                let digits = fraction.bytes().take_while(u8::is_ascii_digit).count();
                if digits == 0 {
                    return Err(shape());
                }
                after = &fraction[digits..];
            }
        }
        rest = after;
    }
    let offset = match rest {
        "" => None,
        "Z" | "z" => Some(0),
        other => Some(parse_utc_offset(other).ok_or_else(shape)?),
    };
    let civil = CivilTime {
        year: i64::from(year),
        month,
        day,
        hour,
        minute,
        second,
    };
    civil
        .validate()
        .map_err(|why| format!("invalid date '{s}': {why}"))?;
    Ok((civil, offset))
}

/// Converts a local wall-clock time to Unix seconds through the active Windows time zone,
/// using the daylight-saving rule in force on that date. `None` when Windows rejects the
/// conversion or returns something that is not a date.
fn local_civil_to_unix_secs(local: &CivilTime) -> Option<i64> {
    use windows_sys::Win32::Foundation::SYSTEMTIME;
    use windows_sys::Win32::System::Time::TzSpecificLocalTimeToSystemTime;

    let local_st = SYSTEMTIME {
        wYear: u16::try_from(local.year).ok()?,
        wMonth: u16::try_from(local.month).ok()?,
        wDayOfWeek: 0,
        wDay: u16::try_from(local.day).ok()?,
        wHour: u16::try_from(local.hour).ok()?,
        wMinute: u16::try_from(local.minute).ok()?,
        wSecond: u16::try_from(local.second).ok()?,
        wMilliseconds: 0,
    };
    // SAFETY: `SYSTEMTIME` is plain integers, so the all-zero value is valid; both pointers
    // reference live stack values for the whole call, and a null zone pointer selects the
    // currently active time zone.
    let mut utc_st: SYSTEMTIME = unsafe { std::mem::zeroed() };
    let converted =
        unsafe { TzSpecificLocalTimeToSystemTime(std::ptr::null(), &local_st, &mut utc_st) } != 0;
    if !converted {
        return None;
    }
    let utc = CivilTime {
        year: i64::from(utc_st.wYear),
        month: u32::from(utc_st.wMonth),
        day: u32::from(utc_st.wDay),
        hour: u32::from(utc_st.wHour),
        minute: u32::from(utc_st.wMinute),
        second: u32::from(utc_st.wSecond),
    };
    utc.validate().ok().map(|()| utc.unix_secs_as_utc())
}

fn system_time_from_unix_secs(secs: i64) -> Option<SystemTime> {
    let distance = Duration::from_secs(secs.unsigned_abs());
    if secs >= 0 {
        UNIX_EPOCH.checked_add(distance)
    } else {
        UNIX_EPOCH.checked_sub(distance)
    }
}

/// Seconds in one unit of an age such as `30m` or `2 hours`; `None` for an unknown unit.
/// Months and years use the fixed lengths `fd` uses (30.44 and 365.25 days); a capital `M`
/// is a month, a lowercase `m` a minute.
fn age_unit_secs(unit: &str) -> Option<u64> {
    if unit == "M" {
        return Some(2_630_016);
    }
    Some(match unit.to_ascii_lowercase().as_str() {
        "s" | "sec" | "secs" | "second" | "seconds" => 1,
        "m" | "min" | "mins" | "minute" | "minutes" => 60,
        "h" | "hr" | "hrs" | "hour" | "hours" => 3_600,
        "d" | "day" | "days" => 86_400,
        "w" | "week" | "weeks" => 604_800,
        "month" | "months" => 2_630_016,
        "y" | "year" | "years" => 31_557_600,
        _ => return None,
    })
}

/// Parses an age such as `30m`, `2h`, `1w`, `2 days`, `1h 30m` or `2 hours ago` into
/// seconds. A trailing `ago` is optional and changes nothing: an age always counts back.
fn parse_age_secs(s: &str) -> Result<u64, String> {
    let split_tail = s
        .len()
        .checked_sub(3)
        .and_then(|cut| Some((s.get(..cut)?, s.get(cut..)?)));
    let body = match split_tail {
        Some((head, tail)) if tail.eq_ignore_ascii_case("ago") => head,
        _ => s,
    };
    let mut rest = body.trim();
    if rest.is_empty() {
        return Err("no amount given".to_string());
    }
    let mut total: u64 = 0;
    while !rest.is_empty() {
        let digits = rest.bytes().take_while(u8::is_ascii_digit).count();
        if digits == 0 {
            return Err(format!("expected a number at '{rest}'"));
        }
        let count: u64 = rest[..digits]
            .parse()
            .map_err(|_| format!("'{}' is too large", &rest[..digits]))?;
        let after = rest[digits..].trim_start();
        let unit_len = after.bytes().take_while(u8::is_ascii_alphabetic).count();
        let unit = &after[..unit_len];
        let unit_secs = age_unit_secs(unit).ok_or_else(|| {
            if unit.is_empty() {
                format!(
                    "'{}' has no unit (s, m, h, d, w, month, y)",
                    &rest[..digits]
                )
            } else {
                format!("unknown unit '{unit}' (use s, m, h, d, w, month, y)")
            }
        })?;
        total = count
            .checked_mul(unit_secs)
            .and_then(|part| total.checked_add(part))
            .ok_or_else(|| "the amount is too large".to_string())?;
        rest = after[unit_len..].trim_start();
    }
    Ok(total)
}

/// Parses the one time argument shared by `fd --changed-within` (alias `--change-newer-than`)
/// and `find -newermt` into an absolute instant.
///
/// Accepted forms:
/// - an age counted back from `now`: `30m`, `2h`, `1w`, `2 days`, `1h 30m`, `2 hours ago`;
/// - a calendar date in local time: `2024-02-29` (local midnight), `2024-02-29 13:05:00`,
///   `2024-02-29T13:05`;
/// - the same with an explicit zone: `2024-02-29T13:05:00Z`, `2024-02-29T13:05:00+02:00`;
/// - `@<unix seconds>`.
///
/// Dates are validated (leap years, month lengths, time of day) and every step uses checked
/// arithmetic, so an impossible or absurdly large value is an error, never a wrapped instant.
fn parse_time_spec(raw: &str, now: SystemTime) -> Result<SystemTime, String> {
    let s = raw.trim();
    let out_of_range = || format!("time '{raw}' is out of range");
    if let Some(unix) = s.strip_prefix('@') {
        let secs: i64 = unix
            .parse()
            .map_err(|_| format!("invalid time '{raw}' (expected @<unix seconds>)"))?;
        return system_time_from_unix_secs(secs).ok_or_else(out_of_range);
    }
    let bytes = s.as_bytes();
    let dated = bytes.len() > 4 && bytes[4] == b'-' && bytes[..4].iter().all(u8::is_ascii_digit);
    if dated {
        let (civil, offset) = parse_civil_time(s)?;
        let secs = match offset {
            Some(east_of_utc) => civil.unix_secs_as_utc() - east_of_utc,
            None => local_civil_to_unix_secs(&civil)
                .ok_or_else(|| format!("cannot convert local time '{raw}' to UTC"))?,
        };
        return system_time_from_unix_secs(secs).ok_or_else(out_of_range);
    }
    let age = parse_age_secs(s).map_err(|why| {
        format!(
            "invalid time '{raw}': {why} (expected an age such as 30m, 2h or '2 days ago', \
             or a date such as 2024-02-29, '2024-02-29 13:05:00' or 2024-02-29T13:05:00Z)"
        )
    })?;
    now.checked_sub(Duration::from_secs(age))
        .ok_or_else(out_of_range)
}

// ============================================================================
// Built-in: `fd` and `find`
// ============================================================================

pub(super) const FD_FLAGS: &[FlagSpec] = &[
    FlagSpec::flag("hidden", Some('H'), Some("hidden")),
    FlagSpec::flag("no_ignore", Some('I'), Some("no-ignore")),
    FlagSpec::flag("ignore_case", Some('i'), Some("ignore-case")),
    FlagSpec::flag("case_sensitive", Some('s'), Some("case-sensitive")),
    FlagSpec::flag("fixed_strings", Some('F'), Some("fixed-strings")),
    FlagSpec::flag("glob", Some('g'), Some("glob")),
    FlagSpec::flag("full_path", Some('p'), Some("full-path")),
    FlagSpec::flag("absolute_path", Some('a'), Some("absolute-path")),
    FlagSpec::flag("print0", Some('0'), Some("print0")),
    FlagSpec::opt_str("color", None, Some("color")),
    FlagSpec::str("extension", Some('e'), Some("extension")),
    FlagSpec::str("type", Some('t'), Some("type")),
    FlagSpec::usize_range("max_depth", Some('d'), Some("max-depth"), 0, usize::MAX),
    FlagSpec::usize_range("max_results", None, Some("max-results"), 1, usize::MAX),
    FlagSpec::flag("max_one", Some('1'), None),
    FlagSpec::str("exclude", Some('E'), Some("exclude")),
    FlagSpec::str("changed_within", None, Some("changed-within"))
        .with_aliases(&["change-newer-than", "newer"]),
];

pub(super) struct FdCommand {
    pub ctx: ExecCtx,
}

impl ShellCommand for FdCommand {
    fn execute(&self, context: ShellCommandContext) -> LocalBoxFuture<'static, ExecuteResult> {
        self.ctx.stats.used_builtin.store(true, Ordering::Relaxed);
        let ctx = self.ctx.clone();
        async move {
            let args = arg_strings(&context.args);
            let cwd = context.state.cwd().clone();
            let mut stdout = context.stdout;
            let mut stderr = context.stderr;
            let code =
                tokio::task::spawn_blocking(move || match run_fd_full_sync(&args, &cwd, &ctx) {
                    Ok((code, out, err)) => {
                        if !out.is_empty() {
                            let _ = stdout.write_all(out.as_bytes());
                        }
                        if !err.is_empty() {
                            let _ = stderr.write_all(err.as_bytes());
                        }
                        code
                    }
                    Err(e) => {
                        let _ = stderr.write_line(&format!("fd: {e}"));
                        if e.starts_with("[blocked by --root") {
                            1
                        } else {
                            2
                        }
                    }
                })
                .await
                .unwrap_or(2);
            ExecuteResult::from_exit_code(code)
        }
        .boxed_local()
    }
}

/// Appends `note` to the run's footer hint, keeping whatever is already there.
fn append_footer_hint(stats: &ExecStats, note: &str) {
    let mut meta = stats.meta.lock();
    meta.hint = Some(match meta.hint.take() {
        Some(existing) if !existing.is_empty() => format!("{existing} · {note}"),
        _ => note.to_string(),
    });
}

/// True when a pattern the regex engine rejected reads like a shell glob (`*.rs`,
/// `src/**/*.ts`, `*.{ts,tsx}`).
fn looks_like_glob_pattern(pattern: &str) -> bool {
    pattern.contains(['*', '?', '[', '{'])
}

fn build_fd_glob(pattern: &str) -> Result<Override, String> {
    let mut ob = OverrideBuilder::new("");
    ob.add(&pattern.replace('\\', "/"))
        .map_err(|e| format!("invalid glob '{pattern}': {e}"))?;
    ob.build()
        .map_err(|e| format!("invalid glob '{pattern}': {e}"))
}

/// Text-only entry point for callers whose signature has no stderr channel (the
/// direct-dispatch table in `exec.rs`). Root and walk errors still decide the exit code; their
/// text is appended to the run's footer hint so it is never silently dropped. Callers that
/// can print stderr should call [`run_fd_full_sync`] instead.
#[cfg(test)]
pub(super) fn run_fd_sync(
    args: &[String],
    cwd: &Path,
    ctx: &ExecCtx,
) -> Result<(i32, String), String> {
    let (code, out, err) = run_fd_full_sync(args, cwd, ctx)?;
    if !err.is_empty() {
        append_footer_hint(&ctx.stats, &err.trim_end().replace('\n', "; "));
    }
    Ok((code, out))
}

/// Runs `fd` and returns `(exit code, stdout, stderr)`.
///
/// A search path that does not exist is reported on stderr and the remaining paths are still
/// searched; an entry the walk could not read is reported the same way. Either makes the
/// exit code 1, and neither discards the matches that were found. `Err` is reserved for
/// requests that cannot run at all (bad flag, bad pattern, `--root` violation).
pub(super) fn run_fd_full_sync(
    args: &[String],
    cwd: &Path,
    ctx: &ExecCtx,
) -> Result<(i32, String, String), String> {
    let parsed = PosixArgParser::parse("fd", FD_FLAGS, args, ParseOptions::default())
        .map_err(|e| e.strip_prefix("fd: ").unwrap_or(&e).to_string())?;

    let hidden = parsed.has("hidden");
    let no_ignore = parsed.has("no_ignore");
    let case_mode = match parsed.last_of(&["ignore_case", "case_sensitive"]) {
        Some("ignore_case") => CaseMode::Insensitive,
        Some("case_sensitive") => CaseMode::Sensitive,
        _ => CaseMode::Smart,
    };
    let fixed_strings = parsed.has("fixed_strings");
    let glob_mode = parsed.has("glob");
    let full_path = parsed.has("full_path");
    let absolute_path = parsed.has("absolute_path");
    let null_sep = parsed.has("print0");
    let max_depth = parsed.last_usize("max_depth");
    let max_results = match parsed.last_of(&["max_results", "max_one"]) {
        Some("max_results") => parsed.last_usize("max_results"),
        Some("max_one") => Some(1),
        _ => None,
    };
    let exts: Vec<String> = parsed
        .strs("extension")
        .into_iter()
        .map(|v| v.trim_start_matches('.').to_ascii_lowercase())
        .collect();
    let mut types = Vec::new();
    for v in parsed.strs("type") {
        let Some(c) = v.chars().next().filter(|c| matches!(c, 'f' | 'd' | 'l')) else {
            return Err(format!("invalid --type '{v}' (expected f, d, or l)"));
        };
        if v.len() > 1 {
            return Err(format!("invalid --type '{v}' (expected f, d, or l)"));
        }
        types.push(c);
    }
    let excludes: Vec<String> = parsed
        .strs("exclude")
        .into_iter()
        .map(|v| {
            let norm = v.replace('\\', "/");
            if norm.starts_with('!') {
                norm
            } else {
                format!("!{norm}")
            }
        })
        .collect();
    // `--changed-within` keeps entries modified at or after this instant.
    let changed_after: Option<SystemTime> = match parsed.last_str("changed_within") {
        Some(spec) => Some(parse_time_spec(spec, SystemTime::now())?),
        None => None,
    };
    let positional = parsed.into_positionals();

    // Every search path is checked up front. A `--root` violation stays fatal; a path that
    // simply does not exist is reported and the others are still searched.
    let mut err_out = String::new();
    let mut pattern_opt: Option<String> = None;
    let mut roots: Vec<PathBuf> = Vec::new();
    let mut positional = positional.into_iter();
    match positional.next() {
        None => roots.push(ctx.resolve_path(cwd, ".", PathAccess::Read)?),
        Some(pat) => {
            let rest: Vec<String> = positional.collect();
            if rest.is_empty() {
                // A lone argument naming a directory is a search path, not a pattern.
                match ctx.resolve_path(cwd, &pat, PathAccess::Read) {
                    Ok(p) if p.is_dir() => roots.push(p),
                    _ => {
                        pattern_opt = Some(pat);
                        roots.push(ctx.resolve_path(cwd, ".", PathAccess::Read)?);
                    }
                }
            } else {
                pattern_opt = Some(pat);
                for raw in rest {
                    let resolved = ctx.resolve_path(cwd, &raw, PathAccess::Read)?;
                    if resolved.exists() {
                        roots.push(resolved);
                    } else {
                        let _ = writeln!(err_out, "fd: '{raw}': No such file or directory");
                    }
                }
            }
        }
    }
    let roots: Vec<PathBuf> = roots
        .into_iter()
        .map(|p| if p.is_dir() { canonicalize_clean(&p).unwrap_or(p) } else { p })
        .collect();

    let mut glob_ov: Option<Override> = None;
    let mut regex_matcher = None;
    let mut auto_glob_note: Option<String> = None;
    if let Some(p) = &pattern_opt {
        if glob_mode {
            glob_ov = Some(build_fd_glob(p)?);
        } else {
            let mut b = RegexMatcherBuilder::new();
            b.fixed_strings(fixed_strings);
            case_mode.apply(&mut b);
            match b.build(p) {
                Ok(m) => regex_matcher = Some(m),
                Err(regex_err) => {
                    // `*.rs` is not a regex at all. It is retried as a glob only after the
                    // regex engine rejected it, so every valid regex keeps its meaning.
                    let as_glob = if !fixed_strings && looks_like_glob_pattern(p) {
                        build_fd_glob(p).ok()
                    } else {
                        None
                    };
                    let Some(ov) = as_glob else {
                        return Err(format!(
                            "invalid pattern '{p}': {regex_err}\n(hint: pass -g for globs or -F for literal)"
                        ));
                    };
                    glob_ov = Some(ov);
                    auto_glob_note = Some(format!(
                        "auto-glob: treated '{p}' as glob (pass -g to silence)"
                    ));
                }
            }
        }
    }

    let no_types = FileTypes::none();
    let walk_cfg = WalkConfig {
        roots: &roots,
        cwd,
        standard_filters: true,
        hidden,
        no_ignore,
        max_depth,
        globs: &excludes,
        types: &no_types,
        name_filter: None,
    };
    let ov_base = WorkspaceWalk::override_base(&roots, cwd);
    let ov = WorkspaceWalk::compile_overrides(ov_base, &excludes)?;
    // Filter inside the visit closure so rejected entries never allocate an
    // owned `WalkedFile`; only matches are pushed.
    let matched: Mutex<Vec<String>> = Mutex::new(Vec::new());
    let early_stop = AtomicBool::new(false);
    let found_count = AtomicUsize::new(0);
    let scanned_count = AtomicUsize::new(0);
    let early_match_cap = max_results.map(|n| n.saturating_mul(4).max(64));
    let outcome = WorkspaceWalk::visit_entries_parallel_with_stop(
        &walk_cfg,
        ctx,
        ov.as_ref(),
        false,
        false,
        false,
        max_results.is_some().then_some(&early_stop),
        Vec::<String>::new,
        |local, entry, _bytes| {
            if let Some(limit) = max_results {
                let scanned = scanned_count.fetch_add(1, Ordering::Relaxed) + 1;
                if scanned >= 20_000 && found_count.load(Ordering::Relaxed) >= limit {
                    early_stop.store(true, Ordering::Relaxed);
                    return;
                }
            }
            if !types.is_empty() {
                let matches_t = types.iter().any(|t| match t {
                    'f' => entry.is_file,
                    'd' => entry.is_dir,
                    'l' => entry.is_symlink,
                    _ => false,
                });
                if !matches_t {
                    return;
                }
            }
            if !exts.is_empty() && (!entry.is_file || !exts.iter().any(|e| e == entry.ext_lower)) {
                return;
            }
            let rel: &str = entry.rel_path.as_ref();
            let fname_or_rel = if entry.file_name.is_empty() { rel } else { entry.file_name };
            let target_str = if full_path { rel } else { fname_or_rel };
            if let Some(ref gp) = glob_ov {
                if !gp.matched(target_str, false).is_whitelist() {
                    return;
                }
            }
            if let Some(ref rm) = regex_matcher {
                if !matches!(rm.is_match(target_str.as_bytes()), Ok(true)) {
                    return;
                }
            }
            // Checked last: it is the only filter that costs a metadata read per entry.
            if let Some(cutoff) = changed_after {
                let recent = fs::symlink_metadata(entry.abs_path)
                    .and_then(|meta| meta.modified())
                    .is_ok_and(|mtime| mtime >= cutoff);
                if !recent {
                    return;
                }
            }
            local.push(if absolute_path {
                entry.abs_path.to_string_lossy().replace('\\', "/")
            } else {
                rel.to_string()
            });
            if let (Some(limit), Some(cap)) = (max_results, early_match_cap) {
                let found = found_count.fetch_add(1, Ordering::Relaxed) + 1;
                if found >= cap || (found >= limit && scanned_count.load(Ordering::Relaxed) >= 20_000) {
                    early_stop.store(true, Ordering::Relaxed);
                }
            }
        },
        |mut local| {
            if !local.is_empty() {
                if let Ok(mut g) = matched.lock() {
                    g.append(&mut local);
                }
            }
        },
    )?;
    if outcome.aborted {
        let mut list = matched.into_inner().unwrap_or_default();
        if list.is_empty() {
            return Ok((124, String::new(), String::new()));
        }
        list.sort();
        if let Some(limit) = max_results {
            list.truncate(limit);
        }
        let mut out = if null_sep {
            list.join("\0")
        } else {
            list.join("\n")
        };
        if !out.is_empty() {
            out.push(if null_sep { '\0' } else { '\n' });
        }
        append_footer_hint(
            &ctx.stats,
            &format!(
                "fd timed out; returned {} partial matches (narrow with -d <depth> or -E <dir>)",
                list.len()
            ),
        );
        return Ok((124, out, err_out));
    }
    let mut list = matched.into_inner().unwrap_or_default();
    // Entries the walk could not read are reported next to the matches, never instead of them.
    let mut walk_errors = outcome.errors;
    walk_errors.sort();
    walk_errors.dedup();
    for e in &walk_errors {
        let _ = writeln!(err_out, "fd: {e}");
    }

    emit_skipped_hint(&ctx.stats, outcome.skipped_ignored, "-HI");
    if let Some(note) = auto_glob_note {
        append_footer_hint(&ctx.stats, &note);
    }
    // Sort before truncating so `--max-results N` / `-1` stay deterministic
    // regardless of parallel walk order.
    list.sort();
    if let Some(limit) = max_results {
        list.truncate(limit);
    }
    let mut out = if null_sep {
        list.join("\0")
    } else {
        list.join("\n")
    };
    if !out.is_empty() {
        out.push(if null_sep { '\0' } else { '\n' });
    }
    Ok((i32::from(!err_out.is_empty()), out, err_out))
}

pub(super) struct FindCommand {
    pub ctx: ExecCtx,
}

impl ShellCommand for FindCommand {
    fn execute(&self, context: ShellCommandContext) -> LocalBoxFuture<'static, ExecuteResult> {
        self.ctx.stats.used_builtin.store(true, Ordering::Relaxed);
        let ctx = self.ctx.clone();
        async move {
            let args = arg_strings(&context.args);
            let cwd = context.state.cwd().clone();
            let env = context.state.env_vars().clone();
            let mut stdout = context.stdout;
            let mut stderr = context.stderr;
            let code = tokio::task::spawn_blocking(move || {
                match run_find_raw_sync(&args, &cwd, &env, &ctx) {
                    // Raw bytes go straight to the pipes: `find -exec cat {} +` over binary
                    // files reaches the next pipeline stage unchanged.
                    Ok(found) => {
                        if !found.stdout.is_empty() {
                            let _ = stdout.write_all(&found.stdout);
                        }
                        if !found.stderr.is_empty() {
                            let _ = stderr.write_all(&found.stderr);
                        }
                        found.code
                    }
                    Err(e) => {
                        let _ = stderr.write_line(&format!("find: {e}"));
                        if e.starts_with("[blocked by --root") { 1 } else { 2 }
                    }
                }
            })
            .await
            .unwrap_or(2);
            ExecuteResult::from_exit_code(code)
        }
        .boxed_local()
    }
}

/// Pre-scans `find` arguments for unsupported predicates so external fallback can run
/// before the built-in walks the filesystem.
pub(super) fn check_find_unsupported_expr(args: &[String]) -> Option<String> {
    let mut i = 0;
    while i < args.len() {
        let a = &args[i];
        if a.starts_with('-') || a == "!" {
            break;
        }
        i += 1;
    }
    while i < args.len() {
        match args[i].as_str() {
            "!" | "-not" | "-print" | "-a" | "-and" => i += 1,
            "-maxdepth" | "-mindepth" | "-type" | "-name" | "-iname" | "-path" | "-size"
            | "-newermt" => {
                i += 2;
            }
            "-exec" => {
                i += 1;
                while i < args.len() && args[i] != ";" && args[i] != "+" {
                    i += 1;
                }
                i += 1;
            }
            other => return Some(format!("find: unsupported flag/expression '{other}'")),
        }
    }
    None
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SizeCmp {
    Less,
    Exactly,
    More,
}

/// `find -size [+-]N[cwbkMG]`. As in GNU find, a file's size is rounded *up* to whole units
/// before the comparison (so `-size -1M` only matches empty files) and a bare number counts
/// 512-byte blocks.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct SizeFilter {
    cmp: SizeCmp,
    count: u64,
    unit_bytes: u64,
}

impl SizeFilter {
    fn parse(raw: &str) -> Result<Self, String> {
        let (cmp, body) = match raw.as_bytes().first() {
            Some(b'+') => (SizeCmp::More, &raw[1..]),
            Some(b'-') => (SizeCmp::Less, &raw[1..]),
            _ => (SizeCmp::Exactly, raw),
        };
        let digits = body.bytes().take_while(u8::is_ascii_digit).count();
        let unit_bytes = match &body[digits..] {
            "" | "b" => 512,
            "c" => 1,
            "w" => 2,
            "k" => 1 << 10,
            "M" => 1 << 20,
            "G" => 1 << 30,
            _ => 0,
        };
        let count = body[..digits].parse::<u64>().ok();
        match (count, unit_bytes) {
            (Some(count), 1..) => Ok(Self {
                cmp,
                count,
                unit_bytes,
            }),
            _ => Err(format!("invalid -size '{raw}' (expected [+-]N[cwbkMG])")),
        }
    }

    fn matches(&self, len: u64) -> bool {
        let units = len.div_ceil(self.unit_bytes);
        match self.cmp {
            SizeCmp::Less => units < self.count,
            SizeCmp::Exactly => units == self.count,
            SizeCmp::More => units > self.count,
        }
    }
}

/// Result of one `find` run. The byte vectors hold exactly what `-exec` commands wrote
/// (never decoded), preceded on stderr by find's own messages.
pub(super) struct FindOutput {
    pub code: i32,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
    /// True when a `-exec` command ran as an external process; decides which code page a
    /// text caller uses to decode the bytes.
    pub external: bool,
}

/// Text wrapper over [`run_find_raw_sync`] for callers that want decoded strings (the
/// direct-dispatch table in `exec.rs`). Binary `-exec` output is decoded lossily here; the
/// raw function keeps it intact.
#[cfg(test)]
pub(super) fn run_find_sync(
    args: &[String],
    cwd: &Path,
    env: &HashMap<OsString, OsString>,
    ctx: &ExecCtx,
) -> Result<(i32, String, String), String> {
    let found = run_find_raw_sync(args, cwd, env, ctx)?;
    let pref = if found.external {
        crate::encoding::fallback_preference_from_env_map(Some(env))
    } else {
        ctx.fallback_preference()
    };
    let out = crate::encoding::decode_vec_smart(found.stdout, pref, true);
    let err = crate::encoding::decode_vec_smart(found.stderr, pref, true);
    ctx.record_lossy_replacements(out.invalid_sequences + err.invalid_sequences);
    Ok((found.code, out.text, err.text))
}

/// Runs `find`.
///
/// A start point that does not exist is reported on stderr and the remaining ones are still
/// walked; an entry the walk could not read is reported the same way. Either makes the exit
/// code 1 (a failing `-exec` command's code takes precedence) and neither discards the
/// matches that were found. `Err` is reserved for requests that cannot run at all (bad
/// expression, `--root` violation).
pub(super) fn run_find_raw_sync(
    args: &[String],
    cwd: &Path,
    env: &HashMap<OsString, OsString>,
    ctx: &ExecCtx,
) -> Result<FindOutput, String> {
    let stats = &ctx.stats;
    let mut i = 0;
    while i < args.len() && !(args[i].starts_with('-') || args[i] == "!") {
        i += 1;
    }
    let start_points: Vec<&str> = if i == 0 {
        vec!["."]
    } else {
        args[..i].iter().map(String::as_str).collect()
    };
    let mut err_out = String::new();
    let mut roots: Vec<PathBuf> = Vec::new();
    for raw in &start_points {
        // A `--root` violation stays fatal; a start point that simply does not exist is not.
        let resolved = ctx.resolve_path(cwd, raw, PathAccess::Read)?;
        if !resolved.exists() {
            let _ = writeln!(err_out, "find: '{raw}': No such file or directory");
            continue;
        }
        roots.push(if resolved.is_dir() {
            canonicalize_clean(&resolved).unwrap_or(resolved)
        } else {
            resolved
        });
    }
    let start_is_dot = start_points.len() == 1
        && roots.len() == 1
        && matches!(start_points[0], "." | "./" | ".\\");

    let mut max_depth: Option<usize> = None;
    let mut min_depth: usize = 0;
    let mut type_filter: Option<(bool, char)> = None;
    let mut name_filters: Vec<(bool, bool, glob::Pattern)> = Vec::new();
    let mut path_filters: Vec<(bool, glob::Pattern)> = Vec::new();
    let mut dotted_path_pattern = false;
    let mut size_filters: Vec<(bool, SizeFilter)> = Vec::new();
    let mut newer_filters: Vec<(bool, SystemTime)> = Vec::new();
    let mut exec_cmd: Option<(String, Vec<String>, bool)> = None;

    let mut next_negated = false;
    while i < args.len() {
        let a = &args[i];
        match a.as_str() {
            "!" | "-not" => {
                next_negated = !next_negated;
                i += 1;
            }
            "-maxdepth" => {
                i += 1;
                let v = args.get(i).ok_or("-maxdepth requires a value")?;
                max_depth = Some(v.parse().map_err(|_| format!("invalid -maxdepth '{v}'"))?);
                next_negated = false;
                i += 1;
            }
            "-mindepth" => {
                i += 1;
                let v = args.get(i).ok_or("-mindepth requires a value")?;
                min_depth = v.parse().map_err(|_| format!("invalid -mindepth '{v}'"))?;
                next_negated = false;
                i += 1;
            }
            "-type" => {
                i += 1;
                let v = args.get(i).ok_or("-type requires a value")?;
                let c = v.chars().next().ok_or("empty -type")?;
                type_filter = Some((next_negated, c));
                next_negated = false;
                i += 1;
            }
            "-name" => {
                i += 1;
                let v = args.get(i).ok_or("-name requires a pattern")?;
                let pat =
                    glob::Pattern::new(v).map_err(|e| format!("invalid -name '{v}': {e}"))?;
                name_filters.push((next_negated, false, pat));
                next_negated = false;
                i += 1;
            }
            "-iname" => {
                i += 1;
                let v = args.get(i).ok_or("-iname requires a pattern")?;
                let pat = glob::Pattern::new(&v.to_ascii_lowercase())
                    .map_err(|e| format!("invalid -iname '{v}': {e}"))?;
                name_filters.push((next_negated, true, pat));
                next_negated = false;
                i += 1;
            }
            "-path" => {
                i += 1;
                let v = args.get(i).ok_or("-path requires a pattern")?;
                let pat = glob::Pattern::new(v).map_err(|e| format!("invalid -path '{v}': {e}"))?;
                dotted_path_pattern |= v.starts_with("./");
                path_filters.push((next_negated, pat));
                next_negated = false;
                i += 1;
            }
            "-size" => {
                i += 1;
                let v = args.get(i).ok_or("-size requires a value")?;
                size_filters.push((next_negated, SizeFilter::parse(v)?));
                next_negated = false;
                i += 1;
            }
            "-newermt" => {
                i += 1;
                let v = args.get(i).ok_or("-newermt requires a date or an age")?;
                let cutoff = parse_time_spec(v, SystemTime::now())
                    .map_err(|why| format!("invalid -newermt: {why}"))?;
                newer_filters.push((next_negated, cutoff));
                next_negated = false;
                i += 1;
            }
            "-exec" => {
                i += 1;
                let mut cmd_parts = Vec::new();
                let mut batch_plus = false;
                while i < args.len() {
                    if args[i] == ";" {
                        break;
                    }
                    if args[i] == "+" {
                        batch_plus = true;
                        break;
                    }
                    cmd_parts.push(args[i].clone());
                    i += 1;
                }
                if i >= args.len() {
                    return Err("-exec missing ';' or '+' terminator".to_string());
                }
                if cmd_parts.is_empty() {
                    return Err("-exec missing command".to_string());
                }
                let prog = cmd_parts.remove(0);
                exec_cmd = Some((prog, cmd_parts, batch_plus));
                next_negated = false;
                i += 1;
            }
            "-print" | "-a" | "-and" => {
                next_negated = false;
                i += 1;
            }
            other => return Err(format!("unsupported expression '{other}'")),
        }
    }

    // GNU find echoes a start point as written, so `find .` there prints `./src` and a
    // pattern such as `-path './src*'` is written against that form. The built-in prints
    // `src`; when the start point is `.` and a `-path` pattern leads with `./`, this run
    // switches to the `./` form for both matching and output, so the pattern works and its
    // leading `./` is preserved. A plain `-path 'src*'` keeps matching in either form.
    let dot_form = start_is_dot && dotted_path_pattern;

    let out_paths = Arc::new(Mutex::new(Vec::<String>::new()));
    let walk_errors = Arc::new(Mutex::new(Vec::<String>::new()));
    let type_filter = Arc::new(type_filter);
    let name_filters = Arc::new(name_filters);
    let path_filters = Arc::new(path_filters);
    let size_filters = Arc::new(size_filters);
    let newer_filters = Arc::new(newer_filters);
    let cwd_owned = cwd.to_path_buf();
    let single_root_prefix = if roots.len() == 1 {
        Some(Arc::new((
            roots[0].clone(),
            DisplayPrefix::resolve(&cwd_owned, &roots[0]),
        )))
    } else {
        None
    };

    struct FlushFind {
        local: Vec<String>,
        shared: Arc<Mutex<Vec<String>>>,
        local_errs: Vec<String>,
        shared_errs: Arc<Mutex<Vec<String>>>,
    }
    impl Drop for FlushFind {
        fn drop(&mut self) {
            if !self.local.is_empty() {
                if let Ok(mut g) = self.shared.lock() {
                    g.append(&mut self.local);
                }
            }
            if !self.local_errs.is_empty() {
                if let Ok(mut g) = self.shared_errs.lock() {
                    g.append(&mut self.local_errs);
                }
            }
        }
    }

    // With every start point missing there is nothing to walk (and no first root to seed
    // the walker with): the errors collected above are the whole result.
    if !roots.is_empty() {
        let permit = WalkPermit::acquire();
        let wb = build_walk(
            &roots,
            false,
            true,
            true,
            max_depth,
            false,
            permit.threads(),
        );
        wb.build_parallel().run(|| {
            let out_paths = out_paths.clone();
            let walk_errors = walk_errors.clone();
            let type_filter = type_filter.clone();
            let name_filters = name_filters.clone();
            let path_filters = path_filters.clone();
            let size_filters = size_filters.clone();
            let newer_filters = newer_filters.clone();
            let cwd_owned = cwd_owned.clone();
            let single_root_prefix = single_root_prefix.clone();
            let ctx_worker = ctx.clone();
            let mut flush = FlushFind {
                local: Vec::new(),
                shared: out_paths,
                local_errs: Vec::new(),
                shared_errs: walk_errors,
            };

            Box::new(move |entry| {
                if ctx_worker.stats.abort_flag.load(Ordering::Relaxed) {
                    return WalkState::Quit;
                }
                let e = match entry {
                    Ok(e) => e,
                    Err(err) => {
                        // An unreadable directory is reported; everything else is still listed.
                        flush.local_errs.push(err.to_string());
                        return WalkState::Continue;
                    }
                };
                if e.depth() < min_depth {
                    return WalkState::Continue;
                }
                if ctx_worker.root.is_some()
                    && e.path_is_symlink()
                    && ctx_worker
                        .resolve_path(&cwd_owned, &e.path().to_string_lossy(), PathAccess::Read)
                        .is_err()
                {
                    return WalkState::Continue;
                }
                let path = e.path();
                let ft = e.file_type();

                if let Some((neg, tc)) = *type_filter {
                    let m = match tc {
                        'f' => ft.map(|f| f.is_file()).unwrap_or(false),
                        'd' => ft.map(|f| f.is_dir()).unwrap_or(false),
                        'l' => ft.map(|f| f.is_symlink()).unwrap_or(false),
                        _ => false,
                    };
                    if m == neg {
                        return WalkState::Continue;
                    }
                }

                let file_name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
                let file_name_lower = file_name.to_ascii_lowercase();
                for (neg, ci, pat) in name_filters.iter() {
                    let m = if *ci {
                        pat.matches(&file_name_lower)
                    } else {
                        pat.matches(file_name)
                    };
                    if m == *neg {
                        return WalkState::Continue;
                    }
                }

                let plain_rel = if let Some(ref sr) = single_root_prefix {
                    sr.1.format_walk_entry(&sr.0, path, None).into_owned()
                } else {
                    format_path_display(&cwd_owned, path)
                };
                let rel = if dot_form && plain_rel != "." {
                    format!("./{plain_rel}")
                } else {
                    plain_rel
                };
                for (neg, pat) in path_filters.iter() {
                    // In `./` form the unprefixed spelling still counts, so `-path 'src*'`
                    // behaves the same whether or not another pattern leads with `./`.
                    let hit = pat.matches(&rel)
                        || (dot_form
                            && rel
                                .strip_prefix("./")
                                .is_some_and(|plain| pat.matches(plain)));
                    if hit == *neg {
                        return WalkState::Continue;
                    }
                }

                // Size and time are checked last: they are the only tests that read metadata.
                if !size_filters.is_empty() || !newer_filters.is_empty() {
                    let meta = e.metadata().ok();
                    for (neg, size) in size_filters.iter() {
                        let hit = meta.as_ref().is_some_and(|m| size.matches(m.len()));
                        if hit == *neg {
                            return WalkState::Continue;
                        }
                    }
                    for (neg, cutoff) in newer_filters.iter() {
                        // `-newermt` is strict: modified *after* the given instant.
                        let hit = meta
                            .as_ref()
                            .and_then(|m| m.modified().ok())
                            .is_some_and(|mtime| mtime > *cutoff);
                        if hit == *neg {
                            return WalkState::Continue;
                        }
                    }
                }

                flush.local.push(rel);
                WalkState::Continue
            })
        });
    }

    if stats.abort_flag.load(Ordering::Relaxed) {
        return Ok(FindOutput {
            code: 124,
            stdout: Vec::new(),
            stderr: Vec::new(),
            external: false,
        });
    }
    let mut list = out_paths.lock().map_err(|_| "lock poisoned".to_string())?;
    list.sort();
    {
        let mut errs = walk_errors
            .lock()
            .map_err(|_| "lock poisoned".to_string())?;
        errs.sort();
        errs.dedup();
        for e in errs.iter() {
            let _ = writeln!(err_out, "find: {e}");
        }
    }
    // Missing start points and unreadable entries make the run exit 1, matches included.
    let own_error_code = i32::from(!err_out.is_empty());

    if let Some((prog, tpl, batch_plus)) = exec_cmd {
        let mut found = FindOutput {
            code: 0,
            stdout: Vec::new(),
            stderr: err_out.into_bytes(),
            external: false,
        };
        // Each command's stdout/stderr is appended as raw bytes: nothing is decoded between
        // the command and whoever reads find's output. The shared helper also bounds
        // `find -exec find -exec ...` nesting and reports capture-cap truncation.
        let run_exec = |full_args: &[String], found: &mut FindOutput| {
            let out = crate::builtins_text::dispatch_nested_raw(
                "find", &prog, full_args, cwd, env, ctx, None,
            );
            if out.exit_code != 0 {
                found.code = out.exit_code;
            }
            found.external |= out.external;
            found.stdout.extend_from_slice(&out.stdout);
            found.stderr.extend_from_slice(&out.stderr);
        };
        if batch_plus {
            const FIND_BATCH_CMD_BUDGET: usize = 16_384;
            let tpl_fixed_bytes: usize = tpl
                .iter()
                .filter(|t| t.as_str() != "{}")
                .map(|t| t.len() + 3)
                .sum::<usize>()
                + prog.len()
                + 16;
            let has_placeholder = tpl.iter().any(|t| t == "{}");
            let mut offset = 0usize;
            while offset < list.len() {
                if stats.abort_flag.load(Ordering::Relaxed) {
                    found.code = 124;
                    return Ok(found);
                }
                let mut used_bytes = tpl_fixed_bytes;
                let mut end = offset;
                while end < list.len() {
                    let arg_cost = list[end].len() + 3;
                    if end > offset && used_bytes.saturating_add(arg_cost) > FIND_BATCH_CMD_BUDGET {
                        break;
                    }
                    used_bytes = used_bytes.saturating_add(arg_cost);
                    end += 1;
                }
                let chunk = &list[offset..end];
                offset = end;

                let mut full_args = Vec::with_capacity(tpl.len() + chunk.len());
                if has_placeholder {
                    for t in &tpl {
                        if t == "{}" {
                            full_args.extend(chunk.iter().cloned());
                        } else {
                            full_args.push(t.clone());
                        }
                    }
                } else {
                    full_args.extend(tpl.iter().cloned());
                    full_args.extend(chunk.iter().cloned());
                }
                run_exec(&full_args, &mut found);
            }
        } else {
            for item in list.iter() {
                if stats.abort_flag.load(Ordering::Relaxed) {
                    found.code = 124;
                    return Ok(found);
                }
                let full_args: Vec<String> = tpl.iter().map(|t| t.replace("{}", item)).collect();
                run_exec(&full_args, &mut found);
            }
        }
        if found.code == 0 {
            found.code = own_error_code;
        }
        return Ok(found);
    }

    let mut out = list.join("\n");
    if !out.is_empty() {
        out.push('\n');
    }
    Ok(FindOutput {
        code: own_error_code,
        stdout: out.into_bytes(),
        stderr: err_out.into_bytes(),
        external: false,
    })
}

// Keep unused-import lints quiet on platforms/configs where NoError isn't directly named
const _: Option<NoError> = None;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::shell::run_command;

    fn temp_dir(tag: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("fastsh_search_{tag}_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// Like `temp_dir`, but spelled canonically (no 8.3 short names) for tests that compare
    /// paths or look at a directory's ancestors.
    fn canonical_temp_dir(tag: &str) -> PathBuf {
        let dir = temp_dir(tag);
        canonicalize_clean(&dir).unwrap_or(dir)
    }

    fn test_ctx() -> ExecCtx {
        ExecCtx {
            stats: Arc::new(ExecStats::default()),
            root: None,
            abort_event: None,
            allowed_read_files: Arc::new(Vec::new()),
        }
    }

    fn argv(args: &[&str]) -> Vec<String> {
        args.iter().map(|a| a.to_string()).collect()
    }

    /// Output lines, sorted, with `\` turned into `/` and a leading `./` removed.
    fn sorted_lines(stdout: &str) -> Vec<String> {
        let mut lines: Vec<String> = stdout
            .lines()
            .map(|l| l.replace('\\', "/").trim_start_matches("./").to_string())
            .collect();
        lines.sort();
        lines
    }

    fn write_file(base: &Path, rel: &str, content: &str) {
        let path = base.join(rel);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, content).unwrap();
    }

    /// Runs `rg` (`is_rg`) or `grep` in-process on the paths named in `args` and returns
    /// `(exit code, stdout, stderr)`. A request that cannot run at all comes back as its exit
    /// code with the message in the stderr slot.
    fn search(is_rg: bool, args: &[&str], cwd: &Path) -> (i32, String, String) {
        match run_search_sync(is_rg, &argv(args), cwd, false, None, None, &test_ctx()) {
            Ok(done) => done,
            Err((code, message)) => (code, String::new(), message),
        }
    }

    /// Like `search`, but searches `input` as piped standard input instead of files.
    fn search_stdin(is_rg: bool, args: &[&str], cwd: &Path, input: &[u8]) -> (i32, String, String) {
        let (mut reader, mut writer) = deno_task_shell::pipe();
        writer.write_all(input).unwrap();
        drop(writer);
        match run_search_sync(
            is_rg,
            &argv(args),
            cwd,
            true,
            Some(&mut reader),
            None,
            &test_ctx(),
        ) {
            Ok(done) => done,
            Err((code, message)) => (code, String::new(), message),
        }
    }

    #[test]
    fn bre_translation_swaps_escaped_and_bare_operators() {
        let cases = [
            (r"test(\|foo", r"test\(|foo"),
            (r"foo\|bar", "foo|bar"),
            (r"a\{1,3\}", "a{1,3}"),
            (r"^\(ab\|cd\)\+$", "^(ab|cd)+$"),
            (r"^ab\{2\}c\?d$", "^ab{2}c?d$"),
            ("^(a|+){}?$", r"^\(a\|\+\)\{\}\?$"),
            // A literal `[` inside a bracket does not nest: the trailing `(` stays literal.
            ("[a[b](", r"[a\[b]\("),
            ("^[[:alpha:]+|]($", r"^[[:alpha:]+|]\($"),
            ("[[=e=][.-.]](", r"[[=e=][.-.]]\("),
            ("^[]][^]]($", r"^[]][^]]\($"),
            (r"^a\\($", r"^a\\\($"),
            (r"^\p{Greek}($", r"^\p{Greek}\($"),
            ("*star", r"\*star"),
            ("^*star", r"^\*star"),
            (r"\(*x\)", r"(\*x)"),
            ("a*b", "a*b"),
            (r"\.\*", r"\.\*"),
            ("plain", "plain"),
        ];
        for (bre, ere) in cases {
            assert_eq!(basic_regex_to_rust(bre), ere, "BRE {bre:?}");
        }
    }

    #[tokio::test]
    async fn grep_uses_basic_regex_operators_by_default() {
        for (command, expected) in [
            (r#"echo "test(1)" | grep "^test(\|^foo""#, "test(1)"),
            (r"echo bar | grep 'foo\|bar'", "bar"),
            (r"echo xaaay | grep 'xa\{1,3\}y'", "xaaay"),
            (r"echo 'xb(' | grep 'x[a[b]('", "xb("),
            (r"echo cdcd | grep -e '^foo$' -e '^\(ab\|cd\)\+$'", "cdcd"),
            (r"echo '(a|+){}?' | grep '^(a|+){}?$'", "(a|+){}?"),
            (r"echo '+(' | grep '^[[:alpha:]+|]($'", "+("),
            (r"echo 'test(1)' | grep --counts -e '^test('", "^test(\t1"),
        ] {
            let result = run_command(command, None, None).await.unwrap();
            assert_eq!(result.exit_code, 0, "{command}: {}", result.stderr);
            assert_eq!(result.stdout.trim_end(), expected, "{command}");
        }
        // In BRE a bare `|` is literal, so plain `foo|bar` does not alternate.
        let r = run_command(r"echo bar | grep 'foo|bar'", None, None).await.unwrap();
        assert_eq!(r.exit_code, 1, "{}", r.stdout);
    }

    #[tokio::test]
    async fn grep_extended_fixed_and_rg_patterns_keep_their_syntax() {
        for (command, expected) in [
            (r"echo cdcd | grep -E '^(ab|cd)+$'", "cdcd"),
            (r"echo bar | grep -E 'foo|bar'", "bar"),
            (r"echo '^a+b$' | grep -F '^a+b$'", "^a+b$"),
            (r"echo 'a\|b' | grep -F 'a\|b'", r"a\|b"),
            (r"echo cdcd | rg '^(ab|cd)+$'", "cdcd"),
            (r"echo bar | rg 'foo|bar'", "bar"),
        ] {
            let result = run_command(command, None, None).await.unwrap();
            assert_eq!(result.exit_code, 0, "{command}: {}", result.stderr);
            assert_eq!(result.stdout.trim_end(), expected, "{command}");
        }
    }

    #[tokio::test]
    async fn grep_count_reports_zero_match_files_but_rg_omits_them() {
        let dir = temp_dir("count_zero");
        std::fs::write(dir.join("a.txt"), "hit\nmiss\nhit\n").unwrap();
        std::fs::write(dir.join("b.txt"), "nothing\n").unwrap();
        let cwd = dir.to_string_lossy().into_owned();

        let r = run_command("grep -c hit a.txt b.txt", Some(&cwd), None).await.unwrap();
        assert_eq!(r.exit_code, 0, "{}", r.stderr);
        assert!(r.stdout.contains("a.txt:2"), "{}", r.stdout);
        assert!(r.stdout.contains("b.txt:0"), "{}", r.stdout);

        let r_single = run_command("grep -c hit b.txt", Some(&cwd), None).await.unwrap();
        assert_eq!(r_single.exit_code, 1, "{}", r_single.stderr);
        assert_eq!(r_single.stdout, "0\n");

        let r_rg = run_command("rg -c hit a.txt b.txt", Some(&cwd), None).await.unwrap();
        assert_eq!(r_rg.exit_code, 0, "{}", r_rg.stderr);
        assert!(r_rg.stdout.contains("a.txt:2"), "{}", r_rg.stdout);
        assert!(!r_rg.stdout.contains("b.txt"), "{}", r_rg.stdout);

        let r_l = run_command("grep -lc hit a.txt b.txt", Some(&cwd), None).await.unwrap();
        assert!(!r_l.stdout.contains("b.txt"), "-l wins over -c: {}", r_l.stdout);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn grep_and_rg_treat_dev_null_as_empty_file() {
        let dir = temp_dir("dev_null");
        std::fs::write(dir.join("f.txt"), "pat\n").unwrap();
        let cwd = dir.to_string_lossy().into_owned();

        let r = run_command("grep -c pat f.txt /dev/null", Some(&cwd), None).await.unwrap();
        assert_eq!(r.exit_code, 0, "{}", r.stderr);
        assert!(r.stderr.is_empty(), "{}", r.stderr);
        assert!(r.stdout.contains("f.txt:1"), "{}", r.stdout);
        assert!(
            r.stdout.contains("/dev/null:0") || r.stdout.contains("NUL:0"),
            "{}",
            r.stdout
        );

        let r_prefix = run_command("grep pat f.txt NUL", Some(&cwd), None).await.unwrap();
        assert_eq!(r_prefix.exit_code, 0, "{}", r_prefix.stderr);
        assert!(r_prefix.stdout.contains("f.txt:pat"), "{}", r_prefix.stdout);

        for cmd in ["grep pat /dev/null", "rg pat /dev/null", "grep -r pat NUL", "rg -c pat NUL"] {
            let r = run_command(cmd, Some(&cwd), None).await.unwrap();
            assert_eq!(r.exit_code, 1, "{cmd}: {}", r.stderr);
            assert!(r.stderr.is_empty(), "{cmd}: {}", r.stderr);
            assert!(r.stdout.is_empty(), "{cmd}: {}", r.stdout);
        }
        let r_c = run_command("grep -c pat /dev/null", Some(&cwd), None).await.unwrap();
        assert_eq!(r_c.exit_code, 1);
        assert_eq!(r_c.stdout, "0\n");

        let r_root = crate::shell::run_command_with_root("grep pat f.txt /dev/null", Some(&cwd), None, Some(&dir))
            .await
            .unwrap();
        assert_eq!(r_root.exit_code, 0, "{}", r_root.stderr);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn grep_missing_file_exits_2_like_rg() {
        let dir = temp_dir("missing");
        std::fs::write(dir.join("f.txt"), "pat\n").unwrap();
        let cwd = dir.to_string_lossy().into_owned();
        for cmd in ["grep pat missing.txt", "rg pat missing.txt", "grep pat f.txt missing.txt"] {
            let r = run_command(cmd, Some(&cwd), None).await.unwrap();
            assert_eq!(r.exit_code, 2, "{cmd}: out={} err={}", r.stdout, r.stderr);
            assert!(r.stderr.contains("missing.txt"), "{cmd}: {}", r.stderr);
        }
        let r_q = run_command("grep -q pat f.txt missing.txt", Some(&cwd), None).await.unwrap();
        assert_eq!(r_q.exit_code, 0, "-q with a match still succeeds: {}", r_q.stderr);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn fd_max_results_and_filters_survive_in_visit_filtering() {
        let dir = temp_dir("fd_filter");
        for name in ["b.rs", "a.rs", "c.txt"] {
            std::fs::write(dir.join(name), "x").unwrap();
        }
        std::fs::create_dir_all(dir.join("sub")).unwrap();
        std::fs::write(dir.join("sub").join("d.rs"), "x").unwrap();
        let cwd = dir.to_string_lossy().into_owned();

        let r = run_command("fd -e rs", Some(&cwd), None).await.unwrap();
        assert_eq!(r.exit_code, 0, "{}", r.stderr);
        let lines: Vec<&str> = r.stdout.lines().collect();
        assert_eq!(lines, vec!["a.rs", "b.rs", "sub/d.rs"], "{}", r.stdout);

        let r_max = run_command("fd -e rs --max-results 2", Some(&cwd), None).await.unwrap();
        assert_eq!(r_max.stdout.lines().collect::<Vec<_>>(), vec!["a.rs", "b.rs"]);
        let r_one = run_command("fd -1 -e rs", Some(&cwd), None).await.unwrap();
        assert_eq!(r_one.stdout, "a.rs\n");

        let r_dir = run_command("fd -t d", Some(&cwd), None).await.unwrap();
        assert_eq!(r_dir.stdout.trim(), "sub", "{}", r_dir.stdout);
        let r_pat = run_command("fd '^c'", Some(&cwd), None).await.unwrap();
        assert_eq!(r_pat.stdout.trim(), "c.txt", "{}", r_pat.stdout);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn time_spec_parses_ages_dates_and_zones() {
        let now = UNIX_EPOCH + Duration::from_secs(2_000_000_000);
        for (spec, secs_ago) in [
            ("30m", 1_800),
            ("2h", 7_200),
            ("2 hours ago", 7_200),
            ("2 days", 172_800),
            ("1w", 604_800),
            ("1h 30m", 5_400),
            ("1h30m", 5_400),
            ("90 SECONDS", 90),
            ("3 Weeks Ago", 1_814_400),
            ("1M", 2_630_016),
            ("1 month", 2_630_016),
            ("1y", 31_557_600),
            ("  45s  ", 45),
            ("0s", 0),
        ] {
            assert_eq!(
                parse_time_spec(spec, now),
                Ok(now - Duration::from_secs(secs_ago)),
                "{spec}"
            );
        }

        for (spec, unix_secs) in [
            ("2024-02-29T12:30:45Z", 1_709_209_845),
            ("2024-02-29 12:30:45Z", 1_709_209_845),
            ("2024-02-29t12:30:45.123z", 1_709_209_845),
            ("2024-02-29T12:30Z", 1_709_209_800),
            ("2024-02-29T12:30:45+02:00", 1_709_202_645),
            ("2024-02-29T12:30:45-0530", 1_709_229_645),
            ("2024-02-29T12:30:45+00", 1_709_209_845),
            ("2024-02-29Z", 1_709_164_800),
            ("2000-02-29T00:00:00Z", 951_782_400),
            ("1970-01-01T00:00:00Z", 0),
            ("@1700000000", 1_700_000_000),
        ] {
            assert_eq!(
                parse_time_spec(spec, now),
                Ok(UNIX_EPOCH + Duration::from_secs(unix_secs)),
                "{spec}"
            );
        }
        // Instants before 1970 are computed, not clamped.
        assert_eq!(
            parse_time_spec("1969-12-31T23:59:59Z", now),
            Ok(UNIX_EPOCH - Duration::from_secs(1))
        );

        // A date without a zone is local time: every spelling of local midnight agrees, and it
        // differs from UTC midnight by a whole number of minutes no larger than any real zone.
        let midnight = parse_time_spec("2024-02-29", now).unwrap();
        assert_eq!(parse_time_spec("2024-02-29 00:00:00", now), Ok(midnight));
        assert_eq!(parse_time_spec("2024-02-29T00:00", now), Ok(midnight));
        assert_eq!(
            parse_time_spec("2024-02-29 12:00:00", now),
            Ok(midnight + Duration::from_secs(43_200))
        );
        let utc_midnight = UNIX_EPOCH + Duration::from_secs(1_709_164_800);
        let shift = if midnight >= utc_midnight {
            midnight.duration_since(utc_midnight)
        } else {
            utc_midnight.duration_since(midnight)
        }
        .unwrap();
        assert!(shift <= Duration::from_secs(14 * 3_600), "{shift:?}");
        assert_eq!(
            (shift.as_secs() % 60, shift.subsec_nanos()),
            (0, 0),
            "{shift:?}"
        );
    }

    #[test]
    fn time_spec_rejects_impossible_dates_bad_shapes_and_overflow() {
        let now = UNIX_EPOCH + Duration::from_secs(2_000_000_000);
        for bad in [
            // Dates and times that do not exist.
            "2023-02-29",
            "1900-02-29",
            "2024-02-30",
            "2024-04-31",
            "2024-13-01",
            "2024-00-10",
            "2024-01-00",
            "2024-01-01 24:00:00",
            "2024-01-01T12:60",
            "2024-01-01T12:00:60",
            "1600-01-01",
            // Shapes that are not a date.
            "2024-1-1",
            "2024-01-01T",
            "2024-01-01T12",
            "2024-01-01T12:00:00.",
            "2024-01-01Zjunk",
            "2024-01-01 junk",
            "2024-01-01T12:00:00+15:00",
            "2024-01-01T12:00:00+02:60",
            // Ages without a number, without a unit, or with an unknown one.
            "",
            "   ",
            "30",
            "5 parsecs",
            "ago",
            "m30",
            "-5m",
            "1h ago ago",
            "@",
            "@12x",
            // Values too large to count or to subtract from `now`.
            "99999999999999999999d",
            "18446744073709551615w",
            "9999999999999999y",
            "500000000000d",
        ] {
            assert!(
                parse_time_spec(bad, now).is_err(),
                "{bad:?} must be rejected"
            );
        }
        for good in ["2024-02-29", "2000-02-29", "2024-12-31 23:59:59"] {
            assert!(
                parse_time_spec(good, now).is_ok(),
                "{good:?} must be accepted"
            );
        }
        // The message names what is wrong rather than only showing the expected shape.
        let no_such_day = parse_time_spec("2023-02-29", now).unwrap_err();
        assert!(
            no_such_day.contains("2023-02 has no day 29"),
            "{no_such_day}"
        );
        let no_such_hour = parse_time_spec("2024-01-01 24:00:00", now).unwrap_err();
        assert!(
            no_such_hour.contains("24:00:00 is not a time of day"),
            "{no_such_hour}"
        );
        let no_unit = parse_time_spec("30", now).unwrap_err();
        assert!(no_unit.contains("has no unit"), "{no_unit}");
    }

    #[test]
    fn find_size_filter_rounds_up_to_whole_units() {
        // (spec, sizes in bytes that match, sizes that do not)
        let cases: &[(&str, &[u64], &[u64])] = &[
            ("-1k", &[0], &[1, 1024, 1025]),
            ("1k", &[1, 1024], &[0, 1025]),
            ("+1k", &[1025, 5000], &[0, 1, 1024]),
            ("2", &[513, 1024], &[512, 1025]),
            ("1b", &[1, 512], &[0, 513]),
            ("1025c", &[1025], &[1024, 1026]),
            ("+0c", &[1], &[0]),
            ("2w", &[3, 4], &[2, 5]),
            ("-1M", &[0], &[1, 1 << 20]),
            ("1G", &[1, 1 << 30], &[0, (1 << 30) + 1]),
        ];
        for (spec, matching, other) in cases {
            let filter = SizeFilter::parse(spec).unwrap();
            for len in *matching {
                assert!(filter.matches(*len), "-size {spec} must match {len} bytes");
            }
            for len in *other {
                assert!(
                    !filter.matches(*len),
                    "-size {spec} must not match {len} bytes"
                );
            }
        }
        for bad in [
            "",
            "+",
            "-",
            "k",
            "1x",
            "1kk",
            "1.5k",
            "+-1k",
            "99999999999999999999",
        ] {
            assert!(SizeFilter::parse(bad).is_err(), "{bad:?} must be rejected");
        }
    }

    #[test]
    fn grep_name_filter_lets_the_last_matching_rule_decide() {
        let filter = |rules: &[(bool, &str)]| NameFilter {
            rules: rules
                .iter()
                .map(|(include, pattern)| (*include, glob::Pattern::new(pattern).unwrap()))
                .collect(),
        };
        // (rules in command-line order, file name, searched?)
        type NameCase<'a> = (&'a [(bool, &'a str)], &'a str, bool);
        let cases: &[NameCase<'_>] = &[
            (&[(true, "*.go")], "a.go", true),
            (&[(true, "*.go")], "b.rs", false),
            (&[(false, "*.go")], "a.go", false),
            (&[(false, "*.go")], "b.rs", true),
            (&[(false, "*.go"), (true, "a.go")], "a.go", true),
            (&[(false, "*.go"), (true, "a.go")], "c.go", false),
            (&[(false, "*.go"), (true, "a.go")], "b.rs", true),
            (&[(true, "*.go"), (false, "*_test.go")], "a.go", true),
            (&[(true, "*.go"), (false, "*_test.go")], "a_test.go", false),
            (&[(true, "*.go"), (false, "*_test.go")], "b.rs", false),
        ];
        for (rules, name, searched) in cases {
            assert_eq!(filter(rules).allows(name), *searched, "{rules:?} on {name}");
        }
    }

    #[test]
    fn file_types_keep_fastsh_names_and_add_user_definitions() {
        // Without `--type-add` the fastsh extension table is used, names lowercased.
        let builtin = build_file_types(&[], &argv(&["RS", "!MD"])).unwrap();
        assert!(matches!(&builtin, FileTypes::Builtin(names) if names == &argv(&["rs", "!md"])));
        assert!(builtin.matches(Path::new("a.rs"), "rs", false));
        assert!(!builtin.matches(Path::new("a.md"), "md", false));

        let keeps = |defs: &[&str], selected: &[&str], file: &str| {
            let types = build_file_types(defs, &argv(selected)).unwrap();
            let ext = file.rsplit('.').next().unwrap().to_ascii_lowercase();
            types.matches(Path::new(file), &ext, false)
        };
        // A user definition selects its own files only.
        assert!(keeps(&["foo:*.foo"], &["foo"], "a.foo"));
        assert!(!keeps(&["foo:*.foo"], &["foo"], "c.rs"));
        // `-T` wins over `-t` whatever the order, as in the fastsh table.
        assert!(!keeps(&["foo:*.foo"], &["rs", "foo", "!foo"], "a.foo"));
        assert!(keeps(&["foo:*.foo"], &["rs", "foo", "!foo"], "c.rs"));
        // An unrelated definition does not change what fastsh's own names match: `py` keeps
        // `.pyw` (not in ripgrep's table) and a bare extension still works as a type.
        assert!(keeps(&["foo:*.foo"], &["py"], "tool.pyw"));
        assert!(keeps(&["foo:*.foo"], &["log"], "run.log"));
        assert!(!keeps(&["foo:*.foo"], &["log"], "run.txt"));
        // A definition may extend an existing name or include other types.
        assert!(keeps(&["py:*.pyx"], &["py"], "fast.pyx"));
        assert!(keeps(
            &["web:*.bar", "both:include:web,rust"],
            &["both"],
            "x.bar"
        ));
        assert!(keeps(
            &["web:*.bar", "both:include:web,rust"],
            &["both"],
            "x.rs"
        ));
        // A defined name is used exactly as typed, even with capitals.
        assert!(keeps(&["Web:*.bar"], &["Web"], "x.bar"));

        for bad in [
            &["nocolon"][..],
            &["a:b:c"],
            &[":*.x"],
            &["x:include:nosuchtype"],
        ] {
            let err = build_file_types(bad, &[]).err().unwrap_or_default();
            assert!(err.contains("invalid --type-add"), "{bad:?}: {err}");
        }
    }

    #[test]
    fn ancestor_ignore_detection_follows_the_git_chain_rules() {
        let base = canonical_temp_dir("ancestor_ignore");
        // `base` holds a `.git`, which ends the `.gitignore` chain there. Only an `.ignore`
        // somewhere above the temp directory could still interfere; on such a machine the
        // "nothing applies" checks cannot be made.
        fs::create_dir_all(base.join(".git").join("info")).unwrap();
        if base
            .ancestors()
            .skip(1)
            .any(|d| d.join(".ignore").is_file())
        {
            let _ = fs::remove_dir_all(&base);
            return;
        }
        let plain = base.join("plain");
        fs::create_dir_all(&plain).unwrap();

        // Nothing above `plain` but an empty repository: no ancestor rule applies.
        assert!(!ancestor_ignore_affects_root(&plain));
        // The repository root's own ignore files are inside the walked tree, not above it...
        fs::write(base.join(".gitignore"), "x\n").unwrap();
        assert!(!ancestor_ignore_affects_root(&base));
        // ...but they are above `plain`: the directory holding `.git` still contributes them.
        assert!(ancestor_ignore_affects_root(&plain));
        fs::remove_file(base.join(".gitignore")).unwrap();
        assert!(!ancestor_ignore_affects_root(&plain));
        let exclude = base.join(".git").join("info").join("exclude");
        fs::write(&exclude, "x\n").unwrap();
        assert!(ancestor_ignore_affects_root(&plain));
        fs::remove_file(&exclude).unwrap();

        // A nested repository ends the chain: `outer/.gitignore` does not reach into `inner`.
        let outer = base.join("outer");
        let inner = outer.join("inner");
        fs::create_dir_all(inner.join(".git")).unwrap();
        fs::create_dir_all(inner.join("sub")).unwrap();
        fs::create_dir_all(outer.join("other")).unwrap();
        fs::write(outer.join(".gitignore"), "x\n").unwrap();
        assert!(!ancestor_ignore_affects_root(&inner));
        assert!(!ancestor_ignore_affects_root(&inner.join("sub")));
        assert!(ancestor_ignore_affects_root(&outer.join("other")));
        // `.ignore` is not a git file: it applies through any number of repositories.
        fs::write(outer.join(".ignore"), "x\n").unwrap();
        assert!(ancestor_ignore_affects_root(&inner));
        assert!(ancestor_ignore_affects_root(&inner.join("sub")));
        let _ = fs::remove_dir_all(&base);
    }

    #[tokio::test]
    async fn noise_dirs_are_pruned_by_default_whatever_ignore_files_exist() {
        let all = [
            "__pycache__/d.txt",
            "node_modules/pkg/b.txt",
            "src/a.txt",
            "target/c.txt",
        ];
        // Three surroundings that used to decide differently: a bare `.git` in the project,
        // a `.gitignore` one level up, and no ignore context at all.
        for layout in ["git_dir", "ancestor_gitignore", "plain"] {
            let base = canonical_temp_dir(&format!("noise_{layout}"));
            let proj = base.join("proj");
            for rel in all {
                write_file(&proj, rel, "needle\n");
            }
            match layout {
                "git_dir" => fs::create_dir_all(proj.join(".git")).unwrap(),
                "ancestor_gitignore" => {
                    fs::write(base.join(".gitignore"), "unrelated.tmp\n").unwrap()
                }
                _ => {}
            }
            let cwd = proj.to_string_lossy().into_owned();

            let found = run_command("rg -l needle", Some(&cwd), None).await.unwrap();
            assert_eq!(
                sorted_lines(&found.stdout),
                ["src/a.txt"],
                "{layout}: {}",
                found.stderr
            );
            let listed = run_command("fd -t f", Some(&cwd), None).await.unwrap();
            assert_eq!(sorted_lines(&listed.stdout), ["src/a.txt"], "{layout}");
            // The footer still says how to see what was skipped.
            assert!(
                listed.hint.as_deref().unwrap_or("").contains("-HI"),
                "{layout}: {:?}",
                listed.hint
            );

            // Escape hatches: `-u` / `-I`, or naming the directory as a search root.
            let unrestricted = run_command("rg -l -u needle", Some(&cwd), None)
                .await
                .unwrap();
            assert_eq!(sorted_lines(&unrestricted.stdout), all, "{layout}");
            let fd_all = run_command("fd -t f -I", Some(&cwd), None).await.unwrap();
            assert_eq!(sorted_lines(&fd_all.stdout), all, "{layout}");
            let explicit = run_command("rg -l needle node_modules", Some(&cwd), None)
                .await
                .unwrap();
            assert_eq!(
                sorted_lines(&explicit.stdout),
                ["node_modules/pkg/b.txt"],
                "{layout}"
            );
            let _ = fs::remove_dir_all(&base);
        }
    }

    #[tokio::test]
    async fn an_ignore_file_above_the_root_is_reread_on_every_walk() {
        let base = canonical_temp_dir("ancestor_cache");
        let proj = base.join("proj");
        write_file(&proj, "keep.txt", "needle\n");
        write_file(&proj, "skipme.txt", "needle\n");
        fs::write(base.join(".gitignore"), "skipme.txt\n").unwrap();
        assert!(ancestor_ignore_affects_root(&proj));
        let cwd = proj.to_string_lossy().into_owned();

        // The directory watcher only sees `proj`, so a cached tree would keep answering from
        // the old `base/.gitignore`. Every walk has to reflect the file as it is now.
        for cmd in ["rg --files", "fd -t f", "rg -l needle"] {
            fs::write(base.join(".gitignore"), "skipme.txt\n").unwrap();
            let before = run_command(cmd, Some(&cwd), None).await.unwrap();
            assert_eq!(
                sorted_lines(&before.stdout),
                ["keep.txt"],
                "{cmd}: {}",
                before.stderr
            );
            fs::write(base.join(".gitignore"), "keep.txt\n").unwrap();
            let after = run_command(cmd, Some(&cwd), None).await.unwrap();
            assert_eq!(
                sorted_lines(&after.stdout),
                ["skipme.txt"],
                "{cmd}: {}",
                after.stderr
            );
        }
        let _ = fs::remove_dir_all(&base);
    }

    #[tokio::test]
    async fn find_and_fd_report_missing_roots_and_still_search_the_rest() {
        let dir = canonical_temp_dir("missing_root");
        write_file(&dir, "a.txt", "x");
        let cwd = dir.to_string_lossy().into_owned();

        let lone = run_command("find nonexist", Some(&cwd), None)
            .await
            .unwrap();
        assert_eq!(lone.exit_code, 1, "{}", lone.stderr);
        assert!(lone.stdout.is_empty(), "{}", lone.stdout);
        assert!(
            lone.stderr
                .contains("find: 'nonexist': No such file or directory"),
            "{}",
            lone.stderr
        );

        let mixed = run_command("find nonexist1 . nonexist2 -name a.txt", Some(&cwd), None)
            .await
            .unwrap();
        assert_eq!(mixed.exit_code, 1, "{}", mixed.stderr);
        assert_eq!(mixed.stdout, "a.txt\n");
        assert!(
            mixed.stderr.contains("nonexist1") && mixed.stderr.contains("nonexist2"),
            "{}",
            mixed.stderr
        );

        let control = run_command("find . -name a.txt", Some(&cwd), None)
            .await
            .unwrap();
        assert_eq!(
            (control.exit_code, control.stdout.as_str()),
            (0, "a.txt\n"),
            "{}",
            control.stderr
        );
        assert!(control.stderr.is_empty(), "{}", control.stderr);

        // Leaving the `--root` fence is still a hard failure, not a "missing path" note.
        let fenced =
            crate::shell::run_command_with_root("find .. nonexist", Some(&cwd), None, Some(&dir))
                .await
                .unwrap();
        assert_eq!(fenced.exit_code, 1, "{}", fenced.stderr);
        assert!(fenced.stdout.is_empty(), "{}", fenced.stdout);
        assert!(
            fenced.stderr.contains("blocked by --root"),
            "{}",
            fenced.stderr
        );

        // `fd`: both missing paths are named, the existing one is searched, exit code 1.
        let ctx = test_ctx();
        let (code, out, err) =
            run_fd_full_sync(&argv(&["a", "nonexist1", ".", "nonexist2"]), &dir, &ctx).unwrap();
        assert_eq!((code, out.as_str()), (1, "a.txt\n"), "{err}");
        assert_eq!(
            err,
            "fd: 'nonexist1': No such file or directory\nfd: 'nonexist2': No such file or directory\n"
        );
        let (code, out, err) = run_fd_full_sync(&argv(&["a", "nonexist"]), &dir, &ctx).unwrap();
        assert_eq!((code, out.as_str()), (1, ""), "{err}");
        assert_eq!(err, "fd: 'nonexist': No such file or directory\n");
        let (code, out, err) = run_fd_full_sync(&argv(&["a"]), &dir, &ctx).unwrap();
        assert_eq!((code, out.as_str(), err.as_str()), (0, "a.txt\n", ""));

        // The text-only wrapper has no stderr to return: the message moves to the footer hint.
        let hint_ctx = test_ctx();
        let (code, out) = run_fd_sync(&argv(&["a", ".", "nonexist"]), &dir, &hint_ctx).unwrap();
        assert_eq!((code, out.as_str()), (1, "a.txt\n"));
        let hint = hint_ctx.stats.meta.lock().hint.clone().unwrap_or_default();
        assert!(
            hint.contains("fd: 'nonexist': No such file or directory"),
            "{hint}"
        );

        // Through the shell the message arrives on stderr or in the hint, depending on which
        // of the two entry points the dispatcher uses; it is never dropped.
        let shell_fd = run_command("fd a . nonexist", Some(&cwd), None)
            .await
            .unwrap();
        assert_eq!(
            (shell_fd.exit_code, shell_fd.stdout.as_str()),
            (1, "a.txt\n"),
            "{}",
            shell_fd.stderr
        );
        let reported = format!(
            "{}{}",
            shell_fd.stderr,
            shell_fd.hint.as_deref().unwrap_or("")
        );
        assert!(
            reported.contains("'nonexist': No such file or directory"),
            "{reported}"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn find_and_fd_report_unreadable_directories_and_keep_their_matches() {
        /// Restores the ACL and removes the tree even when an assertion below panics.
        struct DeniedDir {
            base: PathBuf,
            denied: PathBuf,
            acl_applied: bool,
        }
        impl DeniedDir {
            fn icacls(&self, args: &[&str]) -> bool {
                std::process::Command::new("icacls.exe")
                    .arg(&self.denied)
                    .args(args)
                    .output()
                    .is_ok_and(|o| o.status.success())
            }
        }
        impl Drop for DeniedDir {
            fn drop(&mut self) {
                if self.acl_applied {
                    let _ = self.icacls(&["/remove:d", "*S-1-1-0"]);
                }
                let _ = fs::remove_dir_all(&self.base);
            }
        }

        let base = canonical_temp_dir("walk_denied");
        let mut guard = DeniedDir {
            denied: base.join("denied"),
            base,
            acl_applied: false,
        };
        write_file(&guard.base, "a.txt", "x");
        write_file(&guard.base, "denied/hidden.txt", "x");
        // Deny "list folder" to Everyone; skip quietly where the volume has no ACLs.
        if !guard.icacls(&["/deny", "*S-1-1-0:(RD)"]) {
            return;
        }
        guard.acl_applied = true;
        let cwd = guard.base.to_string_lossy().into_owned();

        let found = run_command("find . -name '*.txt'", Some(&cwd), None)
            .await
            .unwrap();
        assert_eq!(found.exit_code, 1, "{}", found.stderr);
        assert_eq!(found.stdout, "a.txt\n");
        assert!(
            found.stderr.starts_with("find: ") && found.stderr.contains("denied"),
            "{}",
            found.stderr
        );

        let ctx = test_ctx();
        let (code, out, err) = run_fd_full_sync(&argv(&["-I", "txt"]), &guard.base, &ctx).unwrap();
        assert_eq!((code, out.as_str()), (1, "a.txt\n"), "{err}");
        assert!(err.starts_with("fd: ") && err.contains("denied"), "{err}");
    }

    #[tokio::test]
    async fn find_path_patterns_with_a_leading_dot_slash_match_and_keep_it() {
        let dir = temp_dir("find_path");
        write_file(&dir, "src/lib.rs", "x");
        write_file(&dir, "other.txt", "x");
        let cwd = dir.to_string_lossy().into_owned();
        for (cmd, expected) in [
            // A `./` pattern on the `.` start point matches and is echoed in the same form.
            ("find . -maxdepth 1 -path './src*'", "./src\n"),
            ("find . -path './src/*'", "./src/lib.rs\n"),
            ("find . -maxdepth 1 -not -path './src*'", ".\n./other.txt\n"),
            // A plain pattern still matches next to a `./` one.
            ("find . -path './src/*' -path 'src/*.rs'", "./src/lib.rs\n"),
            // Without a `./` pattern nothing changes.
            ("find . -maxdepth 1 -path 'src*'", "src\n"),
            ("find src -maxdepth 1 -path 'src*'", "src\nsrc/lib.rs\n"),
            ("find . -name lib.rs", "src/lib.rs\n"),
            // GNU find would print `src/...` here, which a `./` pattern cannot match.
            ("find src -path './src*'", ""),
        ] {
            let r = run_command(cmd, Some(&cwd), None).await.unwrap();
            assert_eq!(r.exit_code, 0, "{cmd}: {}", r.stderr);
            assert_eq!(r.stdout, expected, "{cmd}");
        }
        let _ = fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn find_size_and_newermt_and_fd_changed_within_filter_on_metadata() {
        let dir = temp_dir("find_meta");
        fs::write(dir.join("empty"), "").unwrap();
        fs::write(dir.join("one"), "x").unwrap();
        fs::write(dir.join("kb"), vec![b'x'; 1024]).unwrap();
        fs::write(dir.join("big"), vec![b'x'; 1025]).unwrap();
        // `one` was last modified at 2001-01-01T00:00:00Z; the others just now.
        let year_2001 = UNIX_EPOCH + Duration::from_secs(978_307_200);
        let one = fs::OpenOptions::new()
            .write(true)
            .open(dir.join("one"))
            .unwrap();
        one.set_modified(year_2001).unwrap();
        drop(one);
        let cwd = dir.to_string_lossy().into_owned();

        for (cmd, expected) in [
            ("find . -type f -size -1k", "empty"),
            ("find . -type f -size 1k", "kb one"),
            ("find . -type f -size +1k", "big"),
            ("find . -type f -size +0c", "big kb one"),
            ("find . -type f -size 1025c", "big"),
            ("find . -type f -not -size +0c", "empty"),
            ("find . -type f -size +0c -not -size +1k", "kb one"),
            ("find . -type f -newermt 2010-01-01", "big empty kb"),
            ("find . -type f -not -newermt 2010-01-01", "one"),
            ("find . -type f -newermt '1 hour ago'", "big empty kb"),
            (
                "find . -type f -newermt 2000-06-01T00:00:00Z",
                "big empty kb one",
            ),
            // `-newermt` is strict: a file modified exactly then is not newer.
            (
                "find . -type f -newermt 2001-01-01T00:00:00Z",
                "big empty kb",
            ),
            ("find . -type f -newermt @978307199", "big empty kb one"),
            ("fd -t f --changed-within=1h", "big empty kb"),
            ("fd -t f --change-newer-than=2010-01-01", "big empty kb"),
            ("fd -t f --newer='2 days ago'", "big empty kb"),
            // `--changed-within` includes the instant itself.
            (
                "fd -t f --changed-within=2001-01-01T00:00:00Z",
                "big empty kb one",
            ),
            (
                "fd -t f --changed-within=2001-01-01T00:00:01Z",
                "big empty kb",
            ),
        ] {
            let r = run_command(cmd, Some(&cwd), None).await.unwrap();
            assert_eq!(r.exit_code, 0, "{cmd}: {}", r.stderr);
            assert_eq!(sorted_lines(&r.stdout).join(" "), expected, "{cmd}");
        }
        for (cmd, complaint) in [
            ("find . -newermt 2023-02-29", "2023-02 has no day 29"),
            ("find . -newermt nonsense", "invalid -newermt"),
            ("find . -size 1x", "invalid -size '1x'"),
            ("fd --changed-within=2023-02-29", "2023-02 has no day 29"),
            ("fd --changed-within=99999999999999999999d", "invalid time"),
        ] {
            let r = run_command(cmd, Some(&cwd), None).await.unwrap();
            assert_eq!(r.exit_code, 2, "{cmd}: {}", r.stdout);
            assert!(r.stderr.contains(complaint), "{cmd}: {}", r.stderr);
        }
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn find_exec_passes_command_output_through_as_raw_bytes() {
        let dir = canonical_temp_dir("find_exec_raw");
        // Neither valid UTF-8 nor text: any decode/re-encode round trip would change it.
        let payload: &[u8] = &[0xff, 0x00, 0xfe, b'\n', 0x80, 0x81];
        fs::write(dir.join("a.bin"), payload).unwrap();
        fs::write(dir.join("b.bin"), payload).unwrap();
        let env = HashMap::new();
        let ctx = test_ctx();
        for terminator in [";", "+"] {
            let args = argv(&[".", "-name", "*.bin", "-exec", "cat", "{}", terminator]);
            let found = run_find_raw_sync(&args, &dir, &env, &ctx).unwrap();
            assert_eq!(found.code, 0, "{}", String::from_utf8_lossy(&found.stderr));
            assert_eq!(
                found.stdout,
                [payload, payload].concat(),
                "-exec ... {terminator}"
            );
            assert!(found.stderr.is_empty() && !found.external);
        }

        // A missing start point makes the run exit 1; the command still ran for the rest.
        let args = argv(&["nonexist", ".", "-name", "a.bin", "-exec", "cat", "{}", ";"]);
        let found = run_find_raw_sync(&args, &dir, &env, &ctx).unwrap();
        assert_eq!(found.code, 1);
        assert_eq!(found.stdout, payload);
        assert_eq!(
            String::from_utf8_lossy(&found.stderr),
            "find: 'nonexist': No such file or directory\n"
        );
        // With nothing to run the command on, the root error is still the result.
        let args = argv(&["nonexist", "-exec", "cat", "{}", ";"]);
        let found = run_find_raw_sync(&args, &dir, &env, &ctx).unwrap();
        assert_eq!((found.code, found.stdout.len()), (1, 0));
        assert!(!found.stderr.is_empty());

        // The text wrapper keeps exit code, listing and messages.
        let (code, out, err) = run_find_sync(
            &argv(&["nonexist", ".", "-name", "a.bin"]),
            &dir,
            &env,
            &ctx,
        )
        .unwrap();
        assert_eq!((code, out.as_str()), (1, "a.bin\n"));
        assert!(err.contains("find: 'nonexist'"), "{err}");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn rg_type_add_defines_types_for_search_file_listing_and_counts() {
        let dir = canonical_temp_dir("type_add");
        for rel in ["a.foo", "b.bar", "c.rs", "sub/d.foo"] {
            write_file(&dir, rel, "needle\n");
        }
        let foo = "--type-add=foo:*.foo";
        // (arguments, files found)
        let cases: &[(&[&str], &str)] = &[
            (
                &["-l", "--type-add", "foo:*.foo", "-t", "foo", "needle"],
                "a.foo sub/d.foo",
            ),
            (&["-l", foo, "-tfoo", "needle"], "a.foo sub/d.foo"),
            (&["-l", foo, "--type=foo", "needle"], "a.foo sub/d.foo"),
            (&["-l", foo, "-T", "foo", "needle"], "b.bar c.rs"),
            (
                &[
                    "-l",
                    foo,
                    "--type-add=bar:*.bar",
                    "-t",
                    "foo",
                    "-t",
                    "bar",
                    "needle",
                ],
                "a.foo b.bar sub/d.foo",
            ),
            (
                &[
                    "-l",
                    foo,
                    "--type-add=both:include:foo,rust",
                    "-t",
                    "both",
                    "needle",
                ],
                "a.foo c.rs sub/d.foo",
            ),
            // fastsh's own short names and bare extensions keep working next to a definition.
            (&["-l", foo, "-t", "rs", "needle"], "c.rs"),
            (&["-l", foo, "-t", "bar", "needle"], "b.bar"),
            // A definition that is never selected changes nothing.
            (&["-l", foo, "needle"], "a.foo b.bar c.rs sub/d.foo"),
            (&["--files", foo, "-t", "foo"], "a.foo sub/d.foo"),
        ];
        // Twice: the first walk reads the disk, a repeat may be answered from the cached tree.
        for pass in ["first walk", "repeat walk"] {
            for (args, expected) in cases {
                let (code, out, err) = search(true, args, &dir);
                assert_eq!(code, 0, "{pass} {args:?}: {err}");
                assert_eq!(sorted_lines(&out).join(" "), *expected, "{pass} {args:?}");
            }
            let (code, out, err) = search(true, &["--counts", foo, "-t", "foo", "needle"], &dir);
            assert_eq!((code, out.as_str()), (0, "needle\t2\n"), "{pass}: {err}");
        }

        // A malformed definition is a usage error; an unknown type name matches no file.
        for bad in ["nocolon", "a:b:c", "x:include:nosuchtype"] {
            let (code, out, err) = search(true, &["-l", "--type-add", bad, "needle"], &dir);
            assert_eq!((code, out.as_str()), (2, ""), "{bad}");
            assert!(
                err.contains(&format!("rg: invalid --type-add '{bad}'")),
                "{bad}: {err}"
            );
        }
        let (code, out, err) = search(true, &["-l", foo, "-t", "nosuchtype", "needle"], &dir);
        assert_eq!((code, out.as_str(), err.as_str()), (1, "", ""));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn rg_max_columns_replaces_long_lines_and_matches_with_a_notice() {
        let dir = canonical_temp_dir("max_columns");
        // 74 bytes holding two matches.
        let long = format!("needle {} needle", "x".repeat(60));
        write_file(&dir, "long.txt", &format!("needle short\n{long}\nplain\n"));
        write_file(&dir, "crlf.txt", "needle short\r\nplain\r\n");
        let whole = format!("needle short\n{long}\n");
        let cut = "needle short\n[Omitted long line with 2 matches]\n";
        let notice = "[Omitted long matching line]\n";
        let three_notices = notice.repeat(3);
        // (arguments, stdout)
        let cases: &[(&[&str], &str)] = &[
            (&["-N", "-M50", "needle", "long.txt"], cut),
            (&["-N", "-M", "50", "needle", "long.txt"], cut),
            (&["-N", "--max-columns=50", "needle", "long.txt"], cut),
            (
                &["-M50", "needle", "long.txt"],
                "1:needle short\n2:[Omitted long line with 2 matches]\n",
            ),
            // Only a line longer than the limit is replaced: 74 bytes pass `-M74`, not `-M73`.
            (&["-N", "-M74", "needle", "long.txt"], whole.as_str()),
            (&["-N", "-M73", "needle", "long.txt"], cut),
            (&["-N", "-M12", "short", "long.txt"], "needle short\n"),
            (
                &["-N", "-M11", "short", "long.txt"],
                "[Omitted long line with 1 matches]\n",
            ),
            // The line terminator is not part of the length, `\r\n` included.
            (&["-N", "-M12", "short", "crlf.txt"], "needle short\n"),
            (
                &["-N", "-M11", "short", "crlf.txt"],
                "[Omitted long line with 1 matches]\n",
            ),
            // `-M0` switches the limit off.
            (&["-N", "-M0", "needle", "long.txt"], whole.as_str()),
            // Under `-o` each printed match is measured, not its line.
            (
                &["-N", "-o", "-M6", "needle", "long.txt"],
                "needle\nneedle\nneedle\n",
            ),
            (
                &["-N", "-o", "-M5", "needle", "long.txt"],
                three_notices.as_str(),
            ),
            // An inverted match has no matches to count.
            (&["-N", "-v", "-M5", "needle", "long.txt"], "plain\n"),
            (&["-N", "-v", "-M4", "needle", "long.txt"], notice),
            // Context lines get their own notice.
            (
                &["-N", "-A1", "-M10", "short", "long.txt"],
                "[Omitted long line with 1 matches]\n[Omitted long context line]\n",
            ),
            (
                &["-A1", "-M12", "short", "long.txt"],
                "1:needle short\n2-[Omitted long context line]\n",
            ),
        ];
        for (args, expected) in cases {
            let (code, out, err) = search(true, args, &dir);
            assert_eq!(code, 0, "{args:?}: {err}");
            assert_eq!(out, *expected, "{args:?}");
        }
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn line_regexp_requires_the_pattern_to_cover_the_whole_line() {
        let dir = canonical_temp_dir("line_regexp");
        let lines = ["foo", "foo bar", "foobar", "  foo", "foo"];
        write_file(&dir, "lf.txt", &format!("{}\n", lines.join("\n")));
        write_file(&dir, "crlf.txt", &format!("{}\r\n", lines.join("\r\n")));
        // (arguments, stdout for the `\n` file)
        let cases: &[(&[&str], &str)] = &[
            (&["-x", "foo"], "foo\nfoo\n"),
            (&["--line-regexp", "foo"], "foo\nfoo\n"),
            (&["-x", "fo*"], "foo\nfoo\n"),
            (&["-x", "-F", "foo"], "foo\nfoo\n"),
            (&["-x", "-i", "FOO"], "foo\nfoo\n"),
            (&["-x", "foo bar"], "foo bar\n"),
            (&["-xn", "foo"], "1:foo\n5:foo\n"),
            (&["-x", "-e", "foo", "-e", "foobar"], "foo\nfoobar\nfoo\n"),
            (&["-x", "-v", "foo"], "foo bar\nfoobar\n  foo\n"),
            (&["-x", "-c", "foo"], "2\n"),
            // Control: `-w` accepts the word anywhere on the line.
            (&["-w", "foo"], "foo\nfoo bar\n  foo\nfoo\n"),
        ];
        for (args, lf_out) in cases {
            for (file, eol) in [("lf.txt", "\n"), ("crlf.txt", "\r\n")] {
                // grep copies each line with its own ending; a `-c` count is not a line copy.
                let mut grep_args = args.to_vec();
                grep_args.push(file);
                let (code, out, err) = search(false, &grep_args, &dir);
                assert_eq!(code, 0, "grep {grep_args:?}: {err}");
                let expected = if args.contains(&"-c") {
                    lf_out.to_string()
                } else {
                    lf_out.replace('\n', eol)
                };
                assert_eq!(out, expected, "grep {grep_args:?}");

                // rg finds the same lines and always ends them with `\n`.
                let mut rg_args = vec!["-N"];
                rg_args.extend_from_slice(args);
                rg_args.push(file);
                let (code, out, err) = search(true, &rg_args, &dir);
                assert_eq!(code, 0, "rg {rg_args:?}: {err}");
                assert_eq!(out, *lf_out, "rg {rg_args:?}");
            }
        }
        // No line is exactly `oo`.
        assert_eq!(
            search(false, &["-x", "oo", "lf.txt"], &dir),
            (1, String::new(), String::new())
        );

        // Piped input takes the same route.
        let piped = search_stdin(false, &["-x", "foo"], &dir, b"foo\r\nfoo bar\r\n");
        assert_eq!(piped, (0, "foo\r\n".to_string(), String::new()));
        let piped = search_stdin(true, &["-xc", "foo"], &dir, b"foo\nfoo bar\nfoo\n");
        assert_eq!(piped, (0, "2\n".to_string(), String::new()));

        // `rg --counts` counts matching lines per pattern, with and without `-F`.
        for file in ["lf.txt", "crlf.txt"] {
            let regex = [
                "--counts", "-x", "-e", "foo", "-e", "foo bar", "-e", "oo", file,
            ];
            let (code, out, err) = search(true, &regex, &dir);
            assert_eq!(
                (code, out.as_str()),
                (0, "foo\t2\nfoo bar\t1\noo\t0\n"),
                "{file}: {err}"
            );
            let literal = ["--counts", "-x", "-F", "-e", "foo", "-e", "oo", file];
            let (code, out, err) = search(true, &literal, &dir);
            assert_eq!(
                (code, out.as_str()),
                (0, "foo\t2\noo\t0\n"),
                "{file}: {err}"
            );
            // Control without `-x`: both strings occur on all five lines.
            let substring = ["--counts", "-F", "-e", "foo", "-e", "oo", file];
            let (code, out, err) = search(true, &substring, &dir);
            assert_eq!(
                (code, out.as_str()),
                (0, "foo\t5\noo\t5\n"),
                "{file}: {err}"
            );
        }
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn grep_include_exclude_and_exclude_dir_choose_files_by_name() {
        let dir = canonical_temp_dir("grep_include");
        let all = "a.go a_test.go b.rs sub/d.go sub/d_test.go vendor/e.go vendor/f.rs";
        for rel in all.split(' ') {
            write_file(&dir, rel, "hit\n");
        }
        let go = "a.go a_test.go sub/d.go sub/d_test.go vendor/e.go";
        let no_vendor = "a.go a_test.go b.rs sub/d.go sub/d_test.go";
        // (arguments placed in `grep -rl <arguments> hit .`, files found)
        let cases: &[(&[&str], &str)] = &[
            (&["--include=*.go"], go),
            (&["--include", "*.go"], go),
            (&["--include=*.go", "--include=*.rs"], all),
            (
                &["--exclude=*_test.go"],
                "a.go b.rs sub/d.go vendor/e.go vendor/f.rs",
            ),
            (
                &["--include=*.go", "--exclude=*_test.go"],
                "a.go sub/d.go vendor/e.go",
            ),
            // The last rule that matches a name decides; a name no rule matches is searched
            // unless the first rule is an `--include`.
            (&["--exclude=*_test.go", "--include=*.go"], all),
            (
                &["--exclude=*.go", "--include=a.go"],
                "a.go b.rs vendor/f.rs",
            ),
            (&["--exclude-dir=vendor"], no_vendor),
            (&["--exclude-dir", "vendor/"], no_vendor),
            (&["--exclude-dir=ven*"], no_vendor),
            (
                &["--exclude-dir=vendor", "--exclude-dir=sub"],
                "a.go a_test.go b.rs",
            ),
            // `--exclude-dir` names directories only.
            (&["--exclude-dir=*.go"], all),
            (
                &["--include=*.go", "--exclude-dir=vendor"],
                "a.go a_test.go sub/d.go sub/d_test.go",
            ),
            // Next to a `-g` whitelist the new flags only narrow it further. (`--exclude` used
            // to be folded into the `-g` list, which turned the pair into "everything".)
            (
                &["-g", "*.go", "--exclude=*_test.go"],
                "a.go sub/d.go vendor/e.go",
            ),
            (
                &["-g", "*.go", "--exclude-dir=vendor"],
                "a.go a_test.go sub/d.go sub/d_test.go",
            ),
            (
                &["-g", "!*_test.go", "--include=*.go"],
                "a.go sub/d.go vendor/e.go",
            ),
        ];
        // Twice: the first walk reads the disk, a repeat may be answered from the cached tree.
        for pass in ["first walk", "repeat walk"] {
            for (filters, expected) in cases {
                let mut args = vec!["-rl"];
                args.extend_from_slice(filters);
                args.extend_from_slice(&["hit", "."]);
                let (code, out, err) = search(false, &args, &dir);
                assert_eq!(code, 0, "{pass} {filters:?}: {err}");
                assert_eq!(
                    sorted_lines(&out).join(" "),
                    *expected,
                    "{pass} {filters:?}"
                );
            }
        }

        // The name rules also apply to files named on the command line.
        let skipped = search(false, &["--include=*.go", "hit", "b.rs"], &dir);
        assert_eq!(skipped, (1, String::new(), String::new()));
        let one_left = search(false, &["--exclude=*.rs", "hit", "b.rs", "a.go"], &dir);
        assert_eq!(one_left, (0, "a.go:hit\n".to_string(), String::new()));

        let (code, out, err) = search(false, &["-rl", "--include=[", "hit", "."], &dir);
        assert_eq!((code, out.as_str()), (2, ""));
        assert!(err.contains("grep: invalid --include glob '['"), "{err}");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn fd_retries_a_rejected_regex_as_a_glob_and_pattern_errors_name_the_way_out() {
        let dir = canonical_temp_dir("auto_glob");
        for rel in ["a.rs", "b.txt", "bb", "sub/c.rs"] {
            write_file(&dir, rel, "foo(bar\n");
        }
        // Returns the run's result and the footer hint it left behind.
        let fd = |args: &[&str]| {
            let ctx = test_ctx();
            let result = run_fd_full_sync(&argv(args), &dir, &ctx);
            let hint = ctx.stats.meta.lock().hint.clone().unwrap_or_default();
            (result, hint)
        };
        let rs_files: Result<(i32, String, String), String> =
            Ok((0, "a.rs\nsub/c.rs\n".to_string(), String::new()));

        // `*.rs` is not a regex at all: it is searched as a glob and the footer says so.
        let (result, hint) = fd(&["*.rs"]);
        assert_eq!(result, rs_files);
        assert!(
            hint.contains("auto-glob: treated '*.rs' as glob (pass -g to silence)"),
            "{hint}"
        );
        // Asking for a glob gives the same list without the note.
        let (result, hint) = fd(&["-g", "*.rs"]);
        assert_eq!(result, rs_files);
        assert!(!hint.contains("auto-glob"), "{hint}");
        // A valid regex keeps its meaning even when it reads like a glob: `b*` is "zero or
        // more b", which every name satisfies. As a glob it would list `b.txt` and `bb` only.
        let (result, hint) = fd(&["b*"]);
        let every_entry = "a.rs\nb.txt\nbb\nsub\nsub/c.rs\n".to_string();
        assert_eq!(result, Ok((0, every_entry, String::new())));
        assert!(!hint.contains("auto-glob"), "{hint}");
        // `-F` asks for the literal text, so nothing is retried.
        let (result, hint) = fd(&["-F", "*.rs"]);
        assert_eq!(result, Ok((0, String::new(), String::new())));
        assert!(!hint.contains("auto-glob"), "{hint}");
        // Neither a regex nor a glob: the error names both ways out.
        let (result, _) = fd(&["foo(bar"]);
        let message = result.unwrap_err();
        assert!(
            message.starts_with("invalid pattern 'foo(bar'"),
            "{message}"
        );
        assert!(
            message.ends_with("(hint: pass -g for globs or -F for literal)"),
            "{message}"
        );

        // rg / grep: a rejected regex is reported with the two ways out, unless `-F` is on.
        let hint = "(hint: use -F for literal or escape regex metacharacters)";
        let (code, out, err) = search(true, &["foo(bar", "."], &dir);
        assert_eq!((code, out.as_str()), (2, ""));
        assert!(
            err.starts_with("rg: invalid pattern") && err.ends_with(hint),
            "{err}"
        );
        let (code, out, err) = search(true, &["-l", "-F", "foo(bar", "."], &dir);
        assert_eq!((code, err.as_str()), (0, ""));
        assert_eq!(sorted_lines(&out).join(" "), "a.rs b.txt bb sub/c.rs");

        let (code, out, err) = search(true, &["--counts", "-e", "foo(bar", "."], &dir);
        assert_eq!((code, out.as_str()), (2, ""));
        assert!(
            err.starts_with("rg: invalid pattern 'foo(bar'") && err.ends_with(hint),
            "{err}"
        );
        let (code, out, err) = search(true, &["--counts", "-F", "-e", "foo(bar", "."], &dir);
        assert_eq!((code, out.as_str(), err.as_str()), (0, "foo(bar\t4\n", ""));

        let (code, out, err) = search(false, &["-E", "foo(bar", "b.txt"], &dir);
        assert_eq!((code, out.as_str()), (2, ""));
        assert!(
            err.starts_with("grep: invalid pattern") && err.ends_with(hint),
            "{err}"
        );
        // In grep's default (basic) syntax a bare `(` is a literal, so there is no error.
        let basic = search(false, &["foo(bar", "b.txt"], &dir);
        assert_eq!(basic, (0, "foo(bar\n".to_string(), String::new()));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn grep_ends_each_printed_line_the_way_its_source_line_ended() {
        let dir = canonical_temp_dir("grep_eol");
        write_file(&dir, "crlf.txt", "alpha\r\nbeta\r\ngamma\r\n");
        write_file(&dir, "lf.txt", "alpha\nbeta\ngamma\n");
        // Both endings in one file, and a last line with no ending at all.
        write_file(&dir, "mixed.txt", "alpha\r\nbeta\ngamma");
        // (grep arguments, stdout)
        let cases: &[(&[&str], &str)] = &[
            (&["beta", "crlf.txt"], "beta\r\n"),
            (&["beta", "lf.txt"], "beta\n"),
            (&["a$", "crlf.txt"], "alpha\r\nbeta\r\ngamma\r\n"),
            (&["-v", "beta", "crlf.txt"], "alpha\r\ngamma\r\n"),
            (&["-n", "-A1", "alpha", "crlf.txt"], "1:alpha\r\n2-beta\r\n"),
            (&["-B1", "gamma", "crlf.txt"], "beta\r\ngamma\r\n"),
            (&["-H", "beta", "crlf.txt"], "crlf.txt:beta\r\n"),
            (&["-h", "beta", "crlf.txt", "lf.txt"], "beta\r\nbeta\n"),
            (&["a", "mixed.txt"], "alpha\r\nbeta\ngamma\n"),
            // Output that is not a copy of a source line keeps a plain `\n`.
            (&["-o", "beta", "crlf.txt"], "beta\n"),
            (&["-c", "a", "crlf.txt"], "3\n"),
            (&["-l", "beta", "crlf.txt"], "crlf.txt\n"),
        ];
        for (args, expected) in cases {
            let (code, out, err) = search(false, args, &dir);
            assert_eq!(code, 0, "grep {args:?}: {err}");
            assert_eq!(out, *expected, "grep {args:?}");
        }
        // The same through a directory walk, fresh and then possibly from cached file bytes.
        for pass in ["first walk", "repeat walk"] {
            let (code, out, err) = search(false, &["-r", "beta", "."], &dir);
            assert_eq!(code, 0, "{pass}: {err}");
            assert_eq!(
                out.replace("./", ""),
                "crlf.txt:beta\r\nlf.txt:beta\nmixed.txt:beta\n",
                "{pass}"
            );
        }
        // Piped input too.
        let piped = search_stdin(false, &["beta"], &dir, b"alpha\r\nbeta\r\n");
        assert_eq!(piped, (0, "beta\r\n".to_string(), String::new()));
        let piped = search_stdin(false, &["-v", "beta"], &dir, b"alpha\r\nbeta\ngamma");
        assert_eq!(piped, (0, "alpha\r\ngamma\n".to_string(), String::new()));

        // rg keeps normalizing every line ending to `\n`.
        let unified = search(true, &["-N", "a", "mixed.txt"], &dir);
        assert_eq!(
            unified,
            (0, "alpha\nbeta\ngamma\n".to_string(), String::new())
        );
        let unified = search(true, &["-N", "beta", "crlf.txt"], &dir);
        assert_eq!(unified, (0, "beta\n".to_string(), String::new()));
        let piped = search_stdin(true, &["beta"], &dir, b"alpha\r\nbeta\r\n");
        assert_eq!(piped, (0, "beta\n".to_string(), String::new()));
        let _ = fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn new_search_flags_reach_the_builtins_through_the_shell() {
        let dir = temp_dir("shell_flags");
        for rel in ["a.go", "a_test.go", "b.foo", "sub/c.go"] {
            write_file(&dir, rel, "hit\r\nlonger line with a hit in it\r\n");
        }
        let cwd = dir.to_string_lossy().into_owned();
        for (cmd, expected) in [
            ("rg -l --type-add='foo:*.foo' -tfoo hit", "b.foo"),
            (
                "grep -rl --include='*.go' --exclude='*_test.go' hit .",
                "a.go sub/c.go",
            ),
            ("grep -rlx --exclude-dir=sub hit .", "a.go a_test.go b.foo"),
            ("fd -t f '*.go'", "a.go a_test.go sub/c.go"),
        ] {
            let r = run_command(cmd, Some(&cwd), None).await.unwrap();
            assert_eq!(r.exit_code, 0, "{cmd}: {}", r.stderr);
            assert_eq!(sorted_lines(&r.stdout).join(" "), expected, "{cmd}");
        }
        let capped = run_command("rg -N -M10 hit a.go", Some(&cwd), None)
            .await
            .unwrap();
        assert_eq!(
            capped.stdout, "hit\n[Omitted long line with 1 matches]\n",
            "{}",
            capped.stderr
        );
        let piped = run_command("cat a.go | grep -x hit", Some(&cwd), None)
            .await
            .unwrap();
        assert_eq!(piped.stdout, "hit\r\n", "{}", piped.stderr);
        let globbed = run_command("fd '*.go'", Some(&cwd), None).await.unwrap();
        assert!(
            globbed.hint.as_deref().unwrap_or("").contains("auto-glob"),
            "{:?}",
            globbed.hint
        );
        let _ = fs::remove_dir_all(&dir);
    }
}
