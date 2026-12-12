//! cook — the user-facing binary for the Cook build system.

mod cache_budget;
mod cache_du;
mod cache_serve;
mod cache_gc;
mod cli;
mod completion;
mod error;
mod iso8601;
mod lsp;
mod pipeline;
mod progress;
mod test_reporter;
mod test_state;
mod watcher;
mod why_render;
mod wire_use;

use clap::CommandFactory;
use cook_cli::diagnostics;

use cli::{Cli, Cmd};
use error::CookError;
use pipeline::{
    builtin_shadows_declared_recipe, cmd_affected, cmd_audit, cmd_cache_dump, cmd_cache_verify, cmd_emit_lua, cmd_init, cmd_menu,
    cmd_run,
    cmd_serve, cmd_test, cmd_why, resolve_project_root, set_invoked_builtin,
    warn_if_builtin_shadows_recipe,
};

fn main() {
    // Must precede argument parsing: when the shell is asking for candidates
    // the argv is a completion request, not a command, and this never returns.
    completion::complete();
    // After `complete()`: completion builds a cache context, and a warning during
    // tab completion would corrupt the shell's candidate list.
    diagnostics::install_stderr_subscriber();

    let version_string: &'static str = Box::leak(Box::new(format!(
        "{} (Cook Standard v{})",
        env!("CARGO_PKG_VERSION"),
        cook_lang::COOK_STANDARD_VERSION,
    )));
    let cli_command = <Cli as CommandFactory>::command().version(version_string);
    let matches = cli_command.get_matches();
    let mut cli = <Cli as clap::FromArgMatches>::from_arg_matches(&matches)
        .expect("clap derive guarantees this conversion");
    if cli.globals.verbose {
        std::env::set_var(cook_contracts::lua_error::BACKTRACE_ENV, "1");
    }
    let output_json = cli.globals.output == "json";
    let file_explicit = cookfile_flag_was_explicit(&matches);
    let result = apply_entry_discovery(&mut cli, file_explicit).and_then(|()| dispatch(cli));

    if let Err(e) = result {
        let msg = diagnostics::sanitize_error(&e.to_string(), diagnostics::backtrace_enabled());
        if output_json {
            eprintln!("{}", diagnostics::json_diagnostic(e.code(), &msg));
        } else if !matches!(e, CookError::TestFailure(_)) {
            // TestFailure: the summary line already conveys the failure count;
            // printing the error message again would be noise.
            eprintln!("cook: {msg}");
        }
        std::process::exit(e.exit_code());
    }
}

/// True when `-f/--file` was given on the command line (any position —
/// clap propagates `global = true` args to the top-level matches).
fn cookfile_flag_was_explicit(matches: &clap::ArgMatches) -> bool {
    matches.value_source("file") == Some(clap::parser::ValueSource::CommandLine)
}

/// Upward Cookfile discovery (§20.2 / CS-0120): when no `-f/--file` was
/// given and the default `Cookfile` is absent in cwd, walk up to the nearest
/// Cookfile and make it the entry point. `cook init` (creates a Cookfile
/// here), `cook modules` (cwd-scoped cook.toml management),
/// `cook cache serve` and `cook cache gc --store` (each takes a directory,
/// reads no Cookfile) are exempt.
fn apply_entry_discovery(cli: &mut Cli, file_explicit: bool) -> Result<(), CookError> {
    let serves_store = matches!(
        &cli.cmd,
        Some(Cmd::Cache(crate::cli::CacheArgs { cmd: crate::cli::CacheCmd::Serve(_) }))
            | Some(Cmd::Cache(crate::cli::CacheArgs {
                cmd: crate::cli::CacheCmd::Gc(crate::cli::CacheGcArgs { store: Some(_), .. })
            }))
    );
    // `cook lsp` serves every Cookfile its editor opens, not the one above cwd.
    if file_explicit
        || serves_store
        || matches!(cli.cmd, Some(Cmd::Init) | Some(Cmd::Modules(_)) | Some(Cmd::Lsp))
    {
        return Ok(());
    }
    if cli.globals.file.is_file() {
        return Ok(()); // nearest Cookfile is cwd — identical to today
    }
    let cwd = std::env::current_dir().map_err(|e| CookError::Other(e.to_string()))?;
    let found = cook_plan::discover_entry_cookfile(
        &cwd,
        cli.globals.root.as_deref(),
    )
    .map_err(|e| CookError::Other(e.to_string()))?;
    cli.globals.file = found;
    Ok(())
}

fn dispatch(cli: Cli) -> Result<(), CookError> {
    let Cli { globals, cmd } = cli;
    // Single chokepoint for the reserved `//<name>` root-anchored target
    // syntax (§20.2.4 / CS-0120): every target-typed subcommand field routes
    // through `Cmd::reserved_target`. The external_subcommand `Recipe` arm
    // validates in `dispatch_recipe` after stripping the `+` escape.
    if let Some(target) = cmd.as_ref().and_then(|c| c.reserved_target()) {
        reject_reserved_root_target(target)?;
    }
    if let Some(name) = cmd.as_ref().and_then(Cmd::built_in_name) {
        if !builtin_shadows_declared_recipe(&globals, name) {
            set_invoked_builtin(name);
        }
    }
    if matches!(
        cmd.as_ref(),
        Some(Cmd::Init | Cmd::Modules(_) | Cmd::Logs(_) | Cmd::EmitLua)
    ) {
        warn_if_builtin_shadows_recipe(&globals);
    }
    let result = match cmd {
        None => cmd_run(&globals, "build", &[], None),
        Some(Cmd::Init) => cmd_init(),
        Some(Cmd::Menu) => cmd_menu(&globals),
        Some(Cmd::List) => cmd_menu(&globals),
        Some(Cmd::Modules(args)) => {
            // §27.1.1 (CS-0220): a named install also declares what it
            // installed. Asked before the run because `run` consumes the args,
            // and acted on only after it succeeds — a module that failed to
            // install is not a module to `use`.
            let declared = cook_modules::installed_names(&args.cmd);
            let code = cook_modules::run(args);
            if code != 0 || declared.is_empty() {
                std::process::exit(code);
            }
            let project_dir =
                std::env::current_dir().map_err(|e| CookError::Other(e.to_string()))?;
            wire_use::wire_use_declarations(&project_dir, &declared)?;
            std::process::exit(0)
        }
        Some(Cmd::Test(args)) => cmd_test(&globals, &args),
        Some(Cmd::Logs(args)) => {
            let selector = if args.last_failed {
                cook_logs::BuildSelector::LastFailed
            } else if let Some(id) = args.build_id.clone() {
                cook_logs::BuildSelector::ByBuildId(id)
            } else if let Some(n) = args.nth {
                cook_logs::BuildSelector::Nth(n)
            } else {
                cook_logs::BuildSelector::Latest
            };
            let project_root = resolve_project_root(&globals)?;
            // COOK-409: `--theme` used to be parsed and discarded here.
            let theme = cook_logs::Theme::from_name(&args.theme).map_err(CookError::Other)?;
            cook_logs::cmd_logs(&project_root, selector, theme)
                .map_err(|e| CookError::Other(e.to_string()))
        }
        Some(Cmd::Cache(args)) => match args.cmd {
            crate::cli::CacheCmd::Verify(v) => cmd_cache_verify(&globals, &v),
            crate::cli::CacheCmd::Dump(d) => cmd_cache_dump(&globals, &d),
            crate::cli::CacheCmd::Du => cache_du::cmd_cache_du(&globals),
            crate::cli::CacheCmd::Gc(g) => cache_gc::cmd_cache_gc(&globals, &g),
            crate::cli::CacheCmd::Serve(s) => cache_serve::cmd_cache_serve(&s),
        },
        Some(Cmd::Serve(args)) => {
            let recipe = args.recipe.as_deref().unwrap_or("build");
            cmd_serve(&globals, recipe, args.config.as_deref())
        }
        Some(Cmd::EmitLua) => cmd_emit_lua(&globals),
        Some(Cmd::Lsp) => lsp::cmd_lsp(),
        Some(Cmd::Affected(args)) => cmd_affected(&globals, &args),
        Some(Cmd::Audit(mut args)) => {
            // Same `@PRESET` handling as `why`: neither flows through `partition_argv`.
            args.config = args.config.as_deref().map(|c| strip_preset_sigil(c).to_string());
            cmd_audit(&globals, &args)
        }
        Some(Cmd::Why(mut args)) => {
            // `why` does not flow through `partition_argv`, so a `@PRESET`
            // sigil lands verbatim in the `config` positional. Strip a leading
            // `@` when the token has the `@<bare-ident>` shape, matching the run
            // path's recognition (COOK-307), so `cook why show @alt` and
            // `--config alt` agree. A non-sigil value passes through unchanged.
            args.config = args
                .config
                .as_deref()
                .map(|c| strip_preset_sigil(c).to_string());
            cmd_why(&globals, &args)
        }
        Some(Cmd::Recipe(parts)) => dispatch_recipe(&globals, &parts),
    };
    // The one place an invocation tells its failed puts, success or not.
    globals.failed_puts.summarize();
    result
}

fn dispatch_recipe(globals: &cli::Globals, parts: &[String]) -> Result<(), CookError> {
    // clap's #[command(external_subcommand)] guarantees `parts` is non-empty
    // when this variant matches; an empty-args invocation goes through the
    // `None` arm of the outer dispatch match (default recipe "build").
    //
    // The `+` sigil escapes a recipe name that would otherwise dispatch to a
    // built-in subcommand (spec §"Recipe escape syntax"). We strip a single
    // leading `+`; `cook ++foo` therefore runs a recipe literally named
    // `+foo`, which is defensible and consistent with the spec's "leading
    // `+`" wording.
    //
    // COOK-36 Task 9: partition_argv splits out @PRESET / --config / -c
    // markers and the `--` end-of-options separator from the positional argv.
    let (first, rest) = parts
        .split_first()
        .expect("external_subcommand variant always carries ≥1 element");

    let recipe = first.strip_prefix('+').unwrap_or(first).to_string();
    reject_reserved_root_target(&recipe)?;

    // clap's external_subcommand captures every post-recipe token into the
    // Vec verbatim (it can't know which are global flags vs. chore params);
    // partition_argv re-extracts the global flags and applies them onto
    // `merged` in place so that `cook build -v` / `cook build --affected
    // --since=main` (Turborepo-style, flags after the recipe name) are
    // honoured the same as `cook -v build` / `cook --affected --since=main build`.
    let mut merged = globals.clone();
    let partitioned = partition_argv(rest, &recipe, &mut merged)?;

    cmd_run(&merged, &recipe, &partitioned.argv, partitioned.preset.as_deref())
}

/// Result of partitioning a recipe's positional argv into the runtime-meaningful
/// pieces. `argv` is the user-facing remainder (chore params etc.); `preset`
/// is the config preset pulled from `@TOKEN` / `--config` forms. Every other
/// `Globals` flag that clap couldn't intercept (because it appeared after the
/// `external_subcommand` catch-all) is applied directly onto the caller's
/// `Globals` in place — see `partition_argv`.
struct PartitionedArgv {
    argv: Vec<String>,
    preset: Option<String>,
}

/// COOK-36 Task 9 + COOK-58 + COOK-193 Task 1: partition the positionals
/// after the recipe name into argv and preset, applying every trailing
/// global flag (`--affected`, `--since`, `-v`, `-q`, `-j`, `--color`,
/// `--output`, `--set`, `-f`, `--root`, `--no-prune`, `--no-auto-gc`,
/// `--no-publish`) onto `globals` in place.
///
/// Preset can come from `@TOKEN` sigil or `--config NAME` / `-c NAME` /
/// `--config=NAME` flag forms. `--since=<ref>` and `--since <ref>` both
/// accepted. The `--` end-of-options separator switches off sigil/flag
/// interpretation for the rest of the line (everything after it is a literal
/// chore param). At most one preset is permitted across all forms.
///
/// This peel is safe because chore params are always `key=value` or bare
/// words — never `-`/`--`-shaped — so any `-flag` token appearing after the
/// recipe name unambiguously belongs to `Globals`, not to the recipe.
fn partition_argv(
    rest: &[String],
    recipe: &str,
    globals: &mut cli::Globals,
) -> Result<PartitionedArgv, CookError> {
    let mut argv: Vec<String> = Vec::new();
    let mut preset: Option<String> = None;
    let mut end_of_options = false;
    let mut iter = rest.iter();
    while let Some(tok) = iter.next() {
        if end_of_options {
            argv.push(tok.clone());
            continue;
        }
        if tok == "--" {
            end_of_options = true;
            continue;
        }
        // @PRESET sigil — but only when the token is `@<bare-ident-shape>`.
        // A token like `@something/else` is treated as a literal param value.
        if let Some(name) = tok.strip_prefix('@') {
            if has_preset_shape(name) {
                if preset.is_some() {
                    return Err(CookError::Other(format!(
                        "chore '{recipe}': multiple config presets supplied; use only one of '@PRESET' or '--config PRESET'"
                    )));
                }
                preset = Some(name.to_string());
                continue;
            }
        }
        // --config NAME / -c NAME (two-token form)
        if tok == "--config" || tok == "-c" {
            let next = iter.next().ok_or_else(|| {
                CookError::Other(format!("'{tok}' requires an argument"))
            })?;
            if preset.is_some() {
                return Err(CookError::Other(format!(
                    "chore '{recipe}': multiple config presets supplied; use only one of '@PRESET' or '--config PRESET'"
                )));
            }
            preset = Some(next.clone());
            continue;
        }
        // --config=NAME single-token form
        if let Some(name) = tok.strip_prefix("--config=") {
            if preset.is_some() {
                return Err(CookError::Other(format!(
                    "chore '{recipe}': multiple config presets supplied; use only one of '@PRESET' or '--config PRESET'"
                )));
            }
            preset = Some(name.to_string());
            continue;
        }
        match tok.as_str() {
            "-v" | "--verbose" => {
                globals.verbose = true;
                continue;
            }
            "-q" | "--quiet" => {
                globals.quiet = true;
                continue;
            }
            "--replay-logs" => {
                globals.replay_logs = true;
                continue;
            }
            "--no-prune" => {
                globals.no_prune = true;
                continue;
            }
            "--no-auto-gc" => {
                globals.no_auto_gc = true;
                continue;
            }
            "--no-publish" => {
                globals.no_publish = true;
                continue;
            }
            "--skip-intermediates" => {
                globals.skip_intermediates = true;
                continue;
            }
            "--affected" => {
                globals.affected = true;
                continue;
            }
            "-j" | "--jobs" => {
                let n = iter
                    .next()
                    .ok_or_else(|| CookError::Other(format!("'{tok}' requires a number")))?;
                globals.jobs = Some(n.parse().map_err(|_| {
                    CookError::Other(format!("'{tok}' expects an integer, got '{n}'"))
                })?);
                continue;
            }
            "--color" => {
                globals.color = iter
                    .next()
                    .ok_or_else(|| CookError::Other("'--color' requires a value".into()))?
                    .clone();
                continue;
            }
            "--output" => {
                globals.output = iter
                    .next()
                    .ok_or_else(|| CookError::Other("'--output' requires a value".into()))?
                    .clone();
                continue;
            }
            "-f" | "--file" => {
                globals.file = iter
                    .next()
                    .ok_or_else(|| CookError::Other(format!("'{tok}' requires a path")))?
                    .into();
                continue;
            }
            "--root" => {
                globals.root = Some(
                    iter.next()
                        .ok_or_else(|| CookError::Other("'--root' requires a path".into()))?
                        .into(),
                );
                continue;
            }
            "--set" => {
                globals.set.push(
                    iter.next()
                        .ok_or_else(|| CookError::Other("'--set' requires KEY=VALUE".into()))?
                        .clone(),
                );
                continue;
            }
            "--since" => {
                globals.since = Some(
                    iter.next()
                        .ok_or_else(|| CookError::Other("'--since' requires a git ref".into()))?
                        .clone(),
                );
                continue;
            }
            other => {
                if let Some(v) = other.strip_prefix("--jobs=") {
                    globals.jobs = Some(v.parse().map_err(|_| {
                        CookError::Other(format!("'--jobs' expects an integer, got '{v}'"))
                    })?);
                    continue;
                }
                if let Some(v) = other.strip_prefix("--color=") {
                    globals.color = v.to_string();
                    continue;
                }
                if let Some(v) = other.strip_prefix("--output=") {
                    globals.output = v.to_string();
                    continue;
                }
                if let Some(v) = other.strip_prefix("--file=") {
                    globals.file = v.into();
                    continue;
                }
                if let Some(v) = other.strip_prefix("--root=") {
                    globals.root = Some(v.into());
                    continue;
                }
                if let Some(v) = other.strip_prefix("--set=") {
                    globals.set.push(v.to_string());
                    continue;
                }
                if let Some(v) = other.strip_prefix("--since=") {
                    globals.since = Some(v.to_string());
                    continue;
                }
            }
        }
        argv.push(tok.clone());
    }
    Ok(PartitionedArgv { argv, preset })
}

/// The shape a preset selector must have after the `@`.
///
/// The same production the Cookfile lexer parses `config NAME` with (App. A's
/// `BARE_IDENTIFIER`), because these are the two ends of one fact: a preset is
/// declared in a Cookfile and selected here (COOK-421).
///
/// The START character matters and was missed the first time: this used to
/// test the continue class against every character, so `cook build @9x` was
/// recognised as a preset selector while `config 9x` cannot be declared. The
/// asymmetry ran the other way from the one the consolidation set out to fix,
/// which is why testing the whole name against one function is the fix rather
/// than sharing a per-character predicate.
use cook_contracts::naming::is_bare_name as has_preset_shape;

/// Strip a leading `@` from a preset token when it has the `@<bare-ident>`
/// shape (the same shape `partition_argv` recognises for the run path). A token
/// that is not a bare-`@`-sigil (empty after `@`, or containing non-preset
/// characters) passes through verbatim, so a legitimately `@`-prefixed config
/// name is never silently altered. Used by `cook why`, which does not flow
/// through `partition_argv` (COOK-307).
fn strip_preset_sigil(token: &str) -> &str {
    match token.strip_prefix('@') {
        Some(rest) if has_preset_shape(rest) => rest,
        _ => token,
    }
}

/// §20.2.4 / CS-0120 reserved syntax: a `//`-prefixed CLI target names a
/// workspace-root-anchored target. v1 reserves the syntax without
/// implementing resolution — reject with a clear diagnostic instead of
/// misparsing the name as a recipe literal.
fn reject_reserved_root_target(target: &str) -> Result<(), CookError> {
    if let Some(rest) = target.strip_prefix("//") {
        return Err(CookError::Other(format!(
            "'//{rest}': root-anchored targets ('//<name>') are reserved syntax and not yet supported; \
             run `cook {rest}` from the workspace root instead"
        )));
    }
    Ok(())
}

#[cfg(test)]
#[path = "tests/entry_discovery_tests.rs"]
mod entry_discovery_tests;

#[cfg(test)]
#[path = "tests/main_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "tests/reserved_target_tests.rs"]
mod reserved_target_tests;
