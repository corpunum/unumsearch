// SPDX-License-Identifier: Apache-2.0
//! unumsearch CLI: index, search, files, status, watch, serve (HTTP), rpc
//! (stdio JSON-RPC 2.0) and mcp (stdio Model Context Protocol server).

mod frontends;

use lexopt::prelude::*;
use serde_json::json;
use std::path::PathBuf;
use std::sync::atomic::AtomicBool;
use std::sync::Arc;
use unumsearch::config::{expand_tilde, Config};
use unumsearch::engine::{Engine, FilesOpts, SearchOpts};

const USAGE: &str = "unumsearch - always-fresh indexed file & code search

USAGE:
  unumsearch [GLOBAL] <command> [ARGS]

COMMANDS (each accepts -h/--help):
  index [--force]                 build or update the index once
  search PATTERN [PATH]           content search (JSON output; --json is accepted, a no-op)
      -F, --literal               literal string (default: regex, like ripgrep)
      -i, --ignore-case           case-insensitive
      -g, --glob GLOB             include/exclude glob (repeatable, '!' negates)
      -l, --files-with-matches    only list files
      -m, --max-matches N         cap on returned matches (CLI default 200; with -l it also caps files)
      --candidates                return unverified index candidates
      --no-scan                   do not scan roots the index does not cover
      --text                      ripgrep-style text output instead of JSON
      --all-roots                 search every configured root (PATH ignored)
  files [PATH]                    list indexed files
      -g, --glob GLOB             glob filter (repeatable)
      --regex RE                  regex on relative path or basename
      --fuzzy QUERY               fuzzy-match relative path and rank by match quality
      --frecency                   record and boost paths returned by fuzzy search
      -m, --max N                 cap (default 5000; --max-files also works)
  status                          index status (JSON)
  excludes                        effective exclude patterns (for rg --ignore-file)
  watch                           keep the index fresh (foreground)
  serve                           watch + HTTP JSON API on --listen
  rpc [--watch]                   JSON-RPC 2.0 over stdio
  mcp [--watch]                   MCP server over stdio

GLOBAL:
  --config FILE                   TOML config (default: $UNUMSEARCH_CONFIG or
                                  <platform config dir>/unumsearch/config.toml)
  --no-default-config             do not read the platform default config file
  --root DIR                      index root (repeatable); without --config the
                                  default config file's roots are NOT merged in
  --split-root DIR                add a root whose children are separate units
  --index-dir DIR                 index location
  --listen ADDR                   HTTP address for serve (default 127.0.0.1:7781)
  --exclude PATTERN               extra gitignore-style exclude (repeatable)
  --max-memory-mb N               build memory budget
";

/// `-h`/`--help` anywhere: the usage text on stdout, exit 0.
fn help() -> ! {
    out_raw(USAGE);
    usage::cmd_exit(0)
}

/// An option the command does not take: say so and point at the usage.
fn bad(a: lexopt::Arg<'_>) -> ! {
    die(format!("{} (see `unumsearch --help`)", a.unexpected()))
}

fn die(msg: impl std::fmt::Display) -> ! {
    eprintln!("unumsearch: {msg}");
    usage::cmd_exit(2)
}

/// Write raw text to stdout; a closed pipe (`| head`) ends the process quietly.
fn out_raw(text: &str) {
    use std::io::Write;
    let mut o = std::io::stdout().lock();
    if o.write_all(text.as_bytes()).is_err() {
        usage::cmd_exit(0);
    }
}

/// Write a line to stdout; a closed pipe (`| head`) ends the process quietly.
fn out(line: &str) {
    use std::io::Write;
    let mut o = std::io::stdout().lock();
    if writeln!(o, "{line}").is_err() {
        usage::cmd_exit(0);
    }
}

fn print(v: &serde_json::Value) {
    out(&serde_json::to_string(v).unwrap_or_default());
}

fn main() {
    let mut p = lexopt::Parser::from_env();
    let mut config_path: Option<PathBuf> = None;
    let mut no_default_config = false;
    let mut roots: Vec<String> = vec![];
    let mut splits: Vec<String> = vec![];
    let mut excludes: Vec<String> = vec![];
    let mut index_dir: Option<String> = None;
    let mut listen: Option<String> = None;
    let mut max_mem: Option<u64> = None;
    let mut cmd: Option<String> = None;
    let mut rest: Vec<std::ffi::OsString> = vec![];

    // Global options come before the command.
    while let Some(arg) = p.next().unwrap_or_else(|e| die(e)) {
        match arg {
            Long("config") => config_path = Some(p.value().unwrap_or_else(|e| die(e)).into()),
            Long("no-default-config") => no_default_config = true,
            Long("root") => roots.push(
                p.value()
                    .unwrap_or_else(|e| die(e))
                    .string()
                    .unwrap_or_else(|e| die(e)),
            ),
            Long("split-root") => {
                let v = p
                    .value()
                    .unwrap_or_else(|e| die(e))
                    .string()
                    .unwrap_or_else(|e| die(e));
                roots.push(v.clone());
                splits.push(v);
            }
            Long("exclude") => excludes.push(
                p.value()
                    .unwrap_or_else(|e| die(e))
                    .string()
                    .unwrap_or_else(|e| die(e)),
            ),
            Long("index-dir") => {
                index_dir = Some(
                    p.value()
                        .unwrap_or_else(|e| die(e))
                        .string()
                        .unwrap_or_else(|e| die(e)),
                )
            }
            Long("listen") => {
                listen = Some(
                    p.value()
                        .unwrap_or_else(|e| die(e))
                        .string()
                        .unwrap_or_else(|e| die(e)),
                )
            }
            Long("max-memory-mb") => {
                max_mem = Some(
                    p.value()
                        .unwrap_or_else(|e| die(e))
                        .parse()
                        .unwrap_or_else(|e| die(e)),
                )
            }
            Short('h') | Long("help") => {
                out_raw(USAGE);
                return;
            }
            // JSON is the default output; accepted before the command too.
            Long("json") => {}
            Short('V') | Long("version") => {
                out(&format!("unumsearch {}", env!("CARGO_PKG_VERSION")));
                return;
            }
            Value(v) => {
                cmd = Some(v.string().unwrap_or_else(|e| die(e)));
                rest = p.raw_args().map(|r| r.collect()).unwrap_or_default();
                break;
            }
            other => bad(other),
        }
    }
    let Some(cmd) = cmd else {
        out_raw(USAGE);
        usage::cmd_exit(2);
    };

    // An explicit --root/--split-root describes the whole corpus: the roots
    // of the platform default config file are not merged in (an explicit
    // --config or $UNUMSEARCH_CONFIG still is). --no-default-config skips the
    // default file in every case.
    let use_default = !no_default_config && roots.is_empty();
    let mut cfg = Config::load_with(config_path.as_deref(), use_default).unwrap_or_else(|e| die(e));
    if !roots.is_empty() {
        cfg.roots.extend(roots);
    }
    cfg.split_roots.extend(splits);
    cfg.excludes.extend(excludes);
    if let Some(d) = index_dir {
        cfg.index_dir = Some(d);
    }
    if let Some(l) = listen {
        cfg.listen = l;
    }
    if let Some(m) = max_mem {
        cfg.max_memory_mb = m;
    }

    // Local-only usage counter (subcommand name only; UNUM_USAGE=off disables).
    usage::cmd_start(
        "unumsearch",
        match cmd.as_str() {
            c @ ("index" | "search" | "files" | "excludes" | "status" | "watch" | "serve"
            | "rpc" | "mcp") => c,
            _ => "unknown",
        },
    );
    let mut sp = lexopt::Parser::from_args(rest);
    match cmd.as_str() {
        "index" => {
            let mut force = false;
            while let Some(a) = sp.next().unwrap_or_else(|e| die(e)) {
                match a {
                    Long("force") => force = true,
                    Long("json") => {}
                    Short('h') | Long("help") => help(),
                    o => bad(o),
                }
            }
            let e = Engine::open(cfg, true).unwrap_or_else(|e| die(e));
            if !e.is_writer() {
                die("another process is writing this index (is `unumsearch serve` running?)");
            }
            let t = std::time::Instant::now();
            e.index_all(force);
            let mut st = e.status();
            st["elapsed_ms"] = json!(t.elapsed().as_millis() as u64);
            print(&st);
        }
        "search" => {
            let mut o = SearchOpts {
                regex: true,
                max_result_bytes: cfg.max_result_bytes(),
                ..Default::default()
            };
            let mut pos: Vec<String> = vec![];
            let mut text = false;
            let mut all = false;
            let (mut m_given, mut f_given) = (false, false);
            while let Some(a) = sp.next().unwrap_or_else(|e| die(e)) {
                match a {
                    Long("all-roots") => all = true,
                    Short('F') | Long("literal") => o.regex = false,
                    Short('i') | Long("ignore-case") => o.case_insensitive = true,
                    Short('s') | Long("case-sensitive") => o.case_insensitive = false,
                    Short('g') | Long("glob") => o.globs.push(
                        sp.value()
                            .unwrap_or_else(|e| die(e))
                            .string()
                            .unwrap_or_else(|e| die(e)),
                    ),
                    Short('l') | Long("files-with-matches") => o.files_only = true,
                    Short('m') | Long("max-matches") => {
                        m_given = true;
                        o.max_matches = sp
                            .value()
                            .unwrap_or_else(|e| die(e))
                            .parse()
                            .unwrap_or_else(|e| die(e))
                    }
                    Long("max-files") => {
                        f_given = true;
                        o.max_files = sp
                            .value()
                            .unwrap_or_else(|e| die(e))
                            .parse()
                            .unwrap_or_else(|e| die(e))
                    }
                    Long("candidates") => o.candidates_only = true,
                    Long("no-scan") => o.scan_fallback = false,
                    Long("text") => text = true,
                    // Output is JSON already; agents often add --json anyway.
                    Long("json") => text = false,
                    Short('e') | Long("regexp") => pos.insert(
                        0,
                        sp.value()
                            .unwrap_or_else(|e| die(e))
                            .string()
                            .unwrap_or_else(|e| die(e)),
                    ),
                    Value(v) => pos.push(v.string().unwrap_or_else(|e| die(e))),
                    Short('h') | Long("help") => help(),
                    o => bad(o),
                }
            }
            if pos.is_empty() {
                die("search needs a PATTERN");
            }
            // CLI-only cap so a careless query cannot flood a small model's context:
            // -m bounds files too under -l; with neither flag, 200 matches / 200 files.
            if !m_given {
                o.max_matches = 200;
            }
            if o.files_only && !f_given {
                o.max_files = o.max_matches.min(o.max_files);
            }
            o.pattern = pos[0].clone();
            o.root = match pos.get(1) {
                Some(p) => expand_tilde(p),
                None => std::env::current_dir().unwrap_or_default(),
            };
            let e = Engine::open(cfg, false).unwrap_or_else(|e| die(e));
            if all {
                match unumsearch::api::search_all_roots(&e, &o) {
                    Ok(v) if text => {
                        let r = &v["result"];
                        if o.files_only || o.candidates_only {
                            for f in r["files"].as_array().into_iter().flatten() {
                                out(f.as_str().unwrap_or_default());
                            }
                        } else {
                            for m in r["matches"].as_array().into_iter().flatten() {
                                out(&format!(
                                    "{}:{}:{}",
                                    m["path"].as_str().unwrap_or_default(),
                                    m["line"],
                                    m["text"].as_str().unwrap_or_default()
                                ));
                            }
                        }
                        if r["files"].as_array().is_none_or(|a| a.is_empty()) {
                            // no match is a normal outcome (grep convention), not a failure
                            usage::cmd_end(true);
                            std::process::exit(1);
                        }
                    }
                    Ok(v) => print(&v),
                    Err(err) => {
                        print(&json!({"ok": false, "error": err}));
                        usage::cmd_exit(2);
                    }
                }
                usage::cmd_end(true);
                return;
            }
            match e.search(&o) {
                Ok(r) if text => {
                    if o.files_only || o.candidates_only {
                        for f in &r.files {
                            out(f);
                        }
                    } else {
                        for m in &r.matches {
                            out(&format!("{}:{}:{}", m.path, m.line, m.text));
                        }
                    }
                    if r.files.is_empty() {
                        usage::cmd_end(true);
                        std::process::exit(1);
                    }
                }
                Ok(r) => print(&json!({"ok": true, "result": r})),
                Err(err) => {
                    print(&json!({"ok": false, "error": err}));
                    usage::cmd_exit(2);
                }
            }
        }
        "files" => {
            let mut o = FilesOpts {
                root: PathBuf::new(),
                globs: vec![],
                regex: None,
                fuzzy: None,
                frecency: false,
                max_files: 5000,
                scan_fallback: true,
                max_result_bytes: cfg.max_result_bytes(),
            };
            let mut path: Option<String> = None;
            while let Some(a) = sp.next().unwrap_or_else(|e| die(e)) {
                match a {
                    Short('g') | Long("glob") => o.globs.push(
                        sp.value()
                            .unwrap_or_else(|e| die(e))
                            .string()
                            .unwrap_or_else(|e| die(e)),
                    ),
                    Long("fuzzy") => {
                        o.fuzzy = Some(
                            sp.value()
                                .unwrap_or_else(|e| die(e))
                                .string()
                                .unwrap_or_else(|e| die(e)),
                        );
                    }
                    Long("frecency") => o.frecency = true,
                    Long("regex") => {
                        o.regex = Some(
                            sp.value()
                                .unwrap_or_else(|e| die(e))
                                .string()
                                .unwrap_or_else(|e| die(e)),
                        )
                    }
                    Short('m') | Long("max") | Long("max-files") => {
                        o.max_files = sp
                            .value()
                            .unwrap_or_else(|e| die(e))
                            .parse()
                            .unwrap_or_else(|e| die(e))
                    }
                    Long("no-scan") => o.scan_fallback = false,
                    Long("json") => {}
                    Value(v) => path = Some(v.string().unwrap_or_else(|e| die(e))),
                    Short('h') | Long("help") => help(),
                    o => bad(o),
                }
            }
            o.root = path
                .map(|p| expand_tilde(&p))
                .unwrap_or_else(|| std::env::current_dir().unwrap_or_default());
            // `files --frecency` records successful fuzzy results; request writer access
            // only for that opt-in path. If another process owns the index, it stays read-only.
            let e = Engine::open(cfg, o.frecency).unwrap_or_else(|e| die(e));
            match e.files(&o) {
                Ok(r) => print(&json!({"ok": true, "result": r})),
                Err(err) => {
                    print(&json!({"ok": false, "error": err}));
                    usage::cmd_exit(2);
                }
            }
        }
        "excludes" => {
            // Effective exclude patterns, in gitignore syntax: pass to
            // `rg --ignore-file` to search exactly the indexed corpus.
            for l in cfg.exclude_lines() {
                out(&l);
            }
        }
        "status" => {
            let e = Engine::open(cfg, false).unwrap_or_else(|e| die(e));
            print(&e.status());
        }
        "watch" | "serve" => {
            let e = Arc::new(Engine::open(cfg, true).unwrap_or_else(|e| die(e)));
            if !e.is_writer() {
                die("another process is already writing this index");
            }
            let stop = Arc::new(AtomicBool::new(false));
            if cmd == "serve" {
                let e2 = e.clone();
                let s2 = stop.clone();
                std::thread::spawn(move || unumsearch::watch::run(e2, s2));
                frontends::http::serve(e);
            } else {
                unumsearch::watch::run(e, stop);
            }
        }
        "rpc" | "mcp" => {
            let mut watch = false;
            while let Some(a) = sp.next().unwrap_or_else(|e| die(e)) {
                match a {
                    Long("watch") => watch = true,
                    Short('h') | Long("help") => help(),
                    o => bad(o),
                }
            }
            let e = Arc::new(Engine::open(cfg, watch).unwrap_or_else(|e| die(e)));
            if watch && e.is_writer() {
                let e2 = e.clone();
                std::thread::spawn(move || {
                    unumsearch::watch::run(e2, Arc::new(AtomicBool::new(false)))
                });
            }
            if cmd == "rpc" {
                frontends::rpc::run(&e);
            } else {
                frontends::mcp::run(&e);
            }
        }
        other => die(format!("unknown command '{other}' (see --help)")),
    }
    usage::cmd_end(true);
}
