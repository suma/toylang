//! `toy` — the build and run tool for toylang programs (BUILD_TOOL.md).
//!
//! What it does is assemble arguments. `poc/logsearch` needed a 25-line
//! shell script and a directory of symlinks to build, because
//! `--core-modules` replaced the stdlib rather than adding to it; B0
//! made the flag repeatable, and this is the layer that stops a person
//! having to type the roots at all.
//!
//! **It holds no semantics.** Every command here is reachable by hand
//! with `compiler` / `interpreter`, and `-v` prints the equivalent
//! invocation so anyone can drop back to that. That is a constraint
//! from the design (§5): a feature only usable through the tool would
//! be a feature the repo's own CLI-driven workflow cannot reach.
//!
//! One binary, using `compiler` and `interpreter` as crates rather
//! than spawning them — a process costs ~30 ms, which is most of what
//! a small build costs at all.

mod clean;
mod collide;
mod fix;
mod fresh;
mod hook;
mod lsp;
mod package;
mod scaffold;
mod test_runner;
mod version;

use std::path::{Path, PathBuf};
use std::process;

use compiler::options::{CompilerOptions, EmitKind};
use interpreter::RunOptions;

const USAGE: &str = "\
toy — build and run toylang programs

usage:
  toy build [PATH] [--release] [--codegen=cranelift|llvm] [--backend aot|jit] [-o OUT] [--profile=compile] [--heap-check=MODE] [--format=text|json] [-v]
  toy run   [PATH] [--release] [--codegen=cranelift|llvm] [--backend aot|jit|vm|tree|all] [--heap-check=MODE] [--format=text|json] [-v] [-- ARGS...]
  toy check [PATH] [--backend aot|vm] [--profile=compile] [--format=text|json|short] [-v]
  toy fix   [PATH] [--dry-run] [--format=text|json]
  toy verify [PATH] [--stdlib] [--inline] [--format=text|json]
                                 (inputs that make a function trap, found by an SMT
                                  solver and replayed; needs z3 or TOY_SMT_SOLVER)
  toy query type|def|refs FILE:LINE:COL... [--in PATH] [--format=text|json]
  toy query callers|callees NAME... [--in PATH] [--format=text|json]
  toy hook                       (a Claude Code PostToolUse hook: checks the edited .t file)
  toy lsp                        (a Language Server on stdin/stdout: diagnostics, hover,
                                  definition, references, symbols, call hierarchy, quick fixes)
  toy clean [PATH] [--all] [--format=text|json] [-v]
  toy new   <DIR> [--format=text|json] [-v]
  toy init  [DIR] [--format=text|json] [-v]
  toy test  [FILTER] [PATH] [--backend aot|vm|all] [-j N] [--list] [--bless] [--heap-check=MODE] [--format=text|json] [-v]
  toy test  [PATH] --check [--seed=N] [-v]
  toy api <MODULE.t> [PATH] [--format=text|json]
  toy effects [PATH] [--format=text|json] [-v]
  toy explain [CODE] [--format=text|json]
  toy version [--format=text|json] [-v]

PATH is a `.t` file or a directory; the package is the nearest
ancestor holding `main.t` or `src/`. Module roots are the stdlib
followed by the package's `src/`, so `src/foo.t` is `foo::` and may
shadow a stdlib module of the same name.

options:
  --release            compile contracts out
  --codegen=BACKEND    cranelift (default) or llvm: what makes the AOT object
  --backend <B>        aot (default for build/run) | jit | vm | tree
                       | all (run: every lane; test: aot and vm, report
                         where they disagree)
  -o, --output PATH    executable path (build only)
  --core-modules DIR   add a module root; repeatable, later wins
  -v, --verbose        print the equivalent compiler/interpreter call
  -j, --jobs N         test: run N jobs at once (default: cores; 1 = serial)
  --list               list the tests instead of running them
  --dry-run            fix: report the edits without writing them
  --bless              test: record the golden files instead of checking
  --check              test: property-check the contracts (requires /
                       ensures) instead of running the test blocks
  --seed=N             test --check: replay a run (decimal or 0x hex)
  --format=text|json   json: the result as one JSON document on stdout,
                       and parse / type / runtime errors as a JSON array
                       on stderr. `run` leaves the program's own output
                       alone and reshapes only the errors. Default text
  --profile=compile    build / check: time each compile phase, report on stderr
  --heap-check=MODE    report: count double frees (run only)
                       poison: stop at a freed block, past a block's end,
                         or at a double free (build, run, test)
                       reuse: poison, and hand freed blocks out again
                         after the quarantine (build, run, test)
  --heap-quarantine=N  reuse: bytes a freed block waits (default 1 MiB)
  --all                clean: remove the link cache and build/ too
  --no-warn-collisions skip the duplicate-name pre-check
  -- ARGS...           arguments for the program (run only)
";

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Backend {
    Aot,
    Jit,
    /// The IR VM — what plain `interpreter` uses.
    Vm,
    /// The tree-walker. Slow, and the oracle when two lanes disagree
    /// (CLAUDE.md says the same thing about `execute_program`).
    Tree,
    /// `toy run --backend all`: interpreter, JIT and AOT side by side,
    /// reporting only a disagreement -- `compiler --all-backends` with
    /// the package's module roots.
    All,
}

impl Backend {
    fn parse(s: &str) -> Result<Self, String> {
        match s {
            "aot" => Ok(Backend::Aot),
            "jit" => Ok(Backend::Jit),
            "vm" => Ok(Backend::Vm),
            "tree" => Ok(Backend::Tree),
            "all" => Ok(Backend::All),
            other => Err(format!(
                "unknown backend `{other}` (expected aot, jit, vm, tree or all)"
            )),
        }
    }
}

struct Args {
    path: PathBuf,
    release: bool,
    /// AOT-LLVM: `--codegen=cranelift|llvm`, the backend for the AOT lane.
    codegen: Option<compiler::Codegen>,
    backend: Option<Backend>,
    output: Option<PathBuf>,
    extra_roots: Vec<PathBuf>,
    verbose: bool,
    program_args: Vec<String>,
    /// The one positional a subcommand may take beyond the path
    /// (`toy api <module>` / `toy explain <code>` /
    /// `toy test <filter>`).
    subject: Option<String>,
    list_only: bool,
    bless: bool,
    /// `--format=json`: the command's result as a JSON document, and
    /// the diagnostics as a JSON array. One flag for both, as
    /// `compiler` and `interpreter` take it.
    json: bool,
    warn_collisions: bool,
    all: bool,
    /// `toy test -j N`. `None` means "as many as the machine has"
    /// (TEST-PARALLEL D2).
    jobs: Option<usize>,
    /// `toy build --profile=compile` (COMPILE-PROFILE).
    compile_profile: bool,
    /// `toy test --check`: property-check the contracts instead of
    /// running the `test` blocks (LLM-LOOP P5, `interpreter --check`).
    check_contracts: bool,
    /// `--seed=N` for `--check`; `None` picks one from the clock.
    seed: Option<u64>,
    /// `--heap-check=` (HEAP-CHECK).
    heap_check: Option<HeapMode>,
    /// `--heap-quarantine=` for reuse mode.
    heap_quarantine: Option<u64>,
    /// `toy fix --dry-run`: report the edits without writing them.
    dry_run: bool,
    /// `toy verify --stdlib`: analyse the stdlib's functions too.
    stdlib: bool,
    /// `toy verify --inline`: follow callee bodies even where a proved
    /// `ensures` could stand for them (VERIFY_PROOF_CONTROL §5).
    inline: bool,
    /// `--format=short`: one diagnostic per line (`toy check` only).
    short: bool,
}

/// `--heap-check=` (HEAP-CHECK): what `compiler` and `interpreter`
/// take, for a package.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum HeapMode {
    Report,
    Poison,
    Reuse,
}

impl HeapMode {
    fn parse(s: &str) -> Result<Self, String> {
        match s {
            "report" => Ok(HeapMode::Report),
            "poison" => Ok(HeapMode::Poison),
            "reuse" => Ok(HeapMode::Reuse),
            other => Err(format!("--heap-check expects `report`, `poison` or `reuse`, got `{other}`")),
        }
    }
}

impl Args {
    fn quarantine(&self) -> u64 {
        self.heap_quarantine.unwrap_or(compiler::all_backends::HEAP_QUARANTINE_DEFAULT)
    }

    /// Instrument a build for poison or reuse mode.
    fn instrument(&self, options: &mut CompilerOptions) {
        options.codegen = self.codegen;
        match self.heap_check {
            Some(HeapMode::Poison) => options.heap_check = true,
            Some(HeapMode::Reuse) => {
                options.heap_check = true;
                options.heap_reuse = Some(self.quarantine());
            }
            Some(HeapMode::Report) | None => {}
        }
    }

    /// Start the interpreter's heap check on this thread.
    fn start_interpreter_heap_check(&self) {
        match self.heap_check {
            Some(HeapMode::Report) => interpreter::heap::heap_check_start(),
            Some(HeapMode::Poison) => interpreter::heap::heap_check_start_poison(),
            Some(HeapMode::Reuse) => {
                interpreter::heap::heap_check_start_reuse(self.quarantine() as usize)
            }
            None => {}
        }
    }

    /// The `--heap-check=...` words for a `-v` line.
    fn show_heap_check(&self) -> String {
        let mode = match self.heap_check {
            None => return String::new(),
            Some(HeapMode::Report) => "report",
            Some(HeapMode::Poison) => "poison",
            Some(HeapMode::Reuse) => "reuse",
        };
        match self.heap_quarantine {
            Some(q) => format!("--heap-check={mode} --heap-quarantine={q} "),
            None => format!("--heap-check={mode} "),
        }
    }
}

fn main() {
    let argv: Vec<String> = std::env::args().skip(1).collect();
    if argv.is_empty() || argv[0] == "-h" || argv[0] == "--help" {
        print!("{USAGE}");
        process::exit(if argv.is_empty() { 2 } else { 0 });
    }
    let command = argv[0].clone();
    let rest = &argv[1..];

    if command == "hook" {
        // Reads the Claude Code hook input on stdin; the exit code is
        // the answer (CLAUDE_CODE_INTEGRATION.md T2).
        process::exit(hook::run());
    }

    if command == "lsp" {
        // A Language Server on stdin / stdout until the client says
        // `exit` (CLAUDE_CODE_INTEGRATION.md T4).
        process::exit(lsp::run());
    }

    if command == "query" {
        if let Err(e) = cmd_query(rest) {
            fail(&e);
        }
        return;
    }

    let takes_subject = matches!(command.as_str(), "api" | "explain" | "test" | "new");
    let args = match parse_args(rest, takes_subject) {
        Ok(a) => a,
        Err(e) => fail(&e),
    };

    if args.compile_profile && command != "build" && command != "check" {
        fail("--profile=compile times a build or a check; only `toy build` and `toy check` take it");
    }
    if (args.check_contracts || args.seed.is_some()) && command != "test" {
        fail("--check / --seed property-check contracts; only `toy test` takes them");
    }
    if args.seed.is_some() && !args.check_contracts {
        fail("--seed picks the inputs `--check` generates; add --check");
    }
    if args.short && command != "check" {
        fail("--format=short prints one diagnostic per line; only `toy check` takes it");
    }
    if args.stdlib && command != "verify" {
        fail("--stdlib widens what `toy verify` analyses; only `toy verify` takes it");
    }
    if args.inline && command != "verify" {
        fail("--inline changes how `toy verify` reads calls; only `toy verify` takes it");
    }
    if args.dry_run && command != "fix" {
        fail("--dry-run reports the edits `toy fix` would make; only `toy fix` takes it");
    }
    if let Err(e) = check_heap_flags(&command, &args) {
        fail(&e);
    }
    let result = match command.as_str() {
        "build" => cmd_build(&args),
        "run" => cmd_run(&args),
        "check" => cmd_check(&args),
        "fix" => cmd_fix(&args),
        "verify" => cmd_verify(&args),
        "test" => cmd_test(&args),
        "clean" => cmd_clean(&args),
        "new" => cmd_new(&args),
        "init" => cmd_init(&args),
        "api" => cmd_api(&args),
        "effects" => cmd_effects(&args),
        "explain" => cmd_explain(&args),
        "version" | "--version" | "-V" => version::run(args.verbose, args.json),
        other => Err(format!("unknown command `{other}`\n\n{USAGE}")),
    };
    if let Err(e) = result {
        fail(&e);
    }
}

/// Which command takes which `--heap-check` mode (HEAP-CHECK).
fn check_heap_flags(command: &str, args: &Args) -> Result<(), String> {
    if args.heap_quarantine.is_some() && args.heap_check != Some(HeapMode::Reuse) {
        return Err("--heap-quarantine applies to --heap-check=reuse only".to_string());
    }
    let Some(mode) = args.heap_check else {
        return Ok(());
    };
    match (command, mode, args.backend) {
        ("build" | "run" | "test", _, _) if args.check_contracts => {
            Err("--heap-check runs the program; `--check` generates inputs instead".to_string())
        }
        ("build", HeapMode::Report, _) => Err(
            "--heap-check=report is read at run time: build normally and run the binary with \
             TOY_HEAP_CHECK=report (or use `toy run --heap-check=report`)"
                .to_string(),
        ),
        ("test", HeapMode::Report, _) => Err(
            "`toy test` stops at a heap error (poison or reuse); a double-free count is \
             `toy run --heap-check=report`"
                .to_string(),
        ),
        ("run", _, Some(Backend::Jit)) => Err(
            "the JIT runs inside `toy`, which a heap stop would take with it; use \
             --backend aot or vm"
                .to_string(),
        ),
        ("run", HeapMode::Poison, Some(Backend::All)) => Err(
            "--heap-check=poison stops the process at the first bad access, which the \
             in-process JIT lane cannot survive; use --backend aot or vm (or reuse / report \
             with --backend all)"
                .to_string(),
        ),
        ("build" | "run" | "test", _, _) => Ok(()),
        _ => Err(format!("--heap-check runs a program; `toy {command}` does not")),
    }
}

fn fail(msg: &str) -> ! {
    eprintln!("toy: {msg}");
    process::exit(1);
}

fn parse_args(argv: &[String], takes_subject: bool) -> Result<Args, String> {
    let mut a = Args {
        path: PathBuf::from("."),
        release: false,
        codegen: None,
        backend: None,
        output: None,
        extra_roots: Vec::new(),
        verbose: false,
        program_args: Vec::new(),
        subject: None,
        list_only: false,
        bless: false,
        json: false,
        warn_collisions: true,
        all: false,
        jobs: None,
        compile_profile: false,
        check_contracts: false,
        seed: None,
        heap_check: None,
        heap_quarantine: None,
        dry_run: false,
        stdlib: false,
        inline: false,
        short: false,
    };
    let mut i = 0usize;
    while i < argv.len() {
        let arg = &argv[i];
        // Everything after a bare `--` belongs to the program, not to
        // `toy`. Without this a program cannot be handed a flag that
        // `toy` also understands.
        if arg == "--" {
            a.program_args = argv[i + 1..].to_vec();
            break;
        }
        match arg.as_str() {
            "--release" => a.release = true,
            s if s.starts_with("--codegen=") => {
                let v = &s["--codegen=".len()..];
                a.codegen = Some(compiler::Codegen::parse(v).ok_or_else(|| {
                    format!("--codegen expects `cranelift` or `llvm`, got `{v}`")
                })?);
            }
            "--list" => a.list_only = true,
            "--bless" => a.bless = true,
            "--no-warn-collisions" => a.warn_collisions = false,
            "--all" => a.all = true,
            "--profile=compile" => a.compile_profile = true,
            "--check" => a.check_contracts = true,
            "--dry-run" => a.dry_run = true,
            "--stdlib" => a.stdlib = true,
            "--inline" => a.inline = true,
            _ if arg.starts_with("--heap-check=") => {
                a.heap_check = Some(HeapMode::parse(&arg["--heap-check=".len()..])?);
            }
            _ if arg.starts_with("--heap-quarantine=") => {
                let raw = &arg["--heap-quarantine=".len()..];
                a.heap_quarantine = Some(raw.parse().map_err(|_| {
                    format!("--heap-quarantine expects a number of bytes, got `{raw}`")
                })?);
            }
            // Decimal or `0x` hex, as `interpreter --check --seed=` takes
            // it -- the report prints the seed in hex to be pasted back.
            _ if arg.starts_with("--seed=") => {
                let raw = &arg["--seed=".len()..];
                let parsed = raw
                    .strip_prefix("0x")
                    .map(|hex| u64::from_str_radix(hex, 16))
                    .unwrap_or_else(|| raw.parse::<u64>());
                a.seed = Some(parsed.map_err(|_| format!("--seed expects a number, got `{raw}`"))?);
            }
            "--format" => {
                i += 1;
                let v = argv.get(i).ok_or("--format needs a value (text or json)")?;
                (a.json, a.short) = parse_format(v)?;
            }
            _ if arg.starts_with("--format=") => {
                (a.json, a.short) = parse_format(&arg["--format=".len()..])?;
            }
            // Folded into `--format`. Named rather than reported as
            // unknown, so a command copied from an old note says what
            // to type instead.
            _ if arg.starts_with("--diagnostics") => {
                return Err(
                    "--diagnostics was folded into --format; use --format=json (or --format=text)"
                        .to_string(),
                );
            }
            "-v" | "--verbose" => a.verbose = true,
            "-j" | "--jobs" => {
                i += 1;
                let v = argv.get(i).ok_or("-j needs a number")?;
                a.jobs = Some(parse_jobs(v)?);
            }
            // `-j8` and `--jobs=8` as well as `-j 8`: every other tool
            // that has this flag takes all three, and a runner people
            // reach for to go faster should not stop to argue about
            // the space.
            _ if arg.starts_with("-j") && arg.len() > 2 => {
                a.jobs = Some(parse_jobs(&arg[2..])?);
            }
            _ if arg.starts_with("--jobs=") => {
                a.jobs = Some(parse_jobs(&arg["--jobs=".len()..])?);
            }
            "--backend" => {
                i += 1;
                let v = argv.get(i).ok_or("--backend needs a value")?;
                a.backend = Some(Backend::parse(v)?);
            }
            "-o" | "--output" => {
                i += 1;
                let v = argv.get(i).ok_or("-o needs a path")?;
                a.output = Some(PathBuf::from(v));
            }
            "--core-modules" => {
                i += 1;
                let v = argv.get(i).ok_or("--core-modules needs a directory")?;
                a.extra_roots.push(PathBuf::from(v));
            }
            other if other.starts_with("--backend=") => {
                a.backend = Some(Backend::parse(&other["--backend=".len()..])?);
            }
            other if other.starts_with("--core-modules=") => {
                a.extra_roots
                    .push(PathBuf::from(&other["--core-modules=".len()..]));
            }
            other if other.starts_with('-') && other.len() > 1 => {
                return Err(format!("unknown option `{other}`\n\n{USAGE}"));
            }
            other => {
                // `api` and `explain` take their subject first, then
                // an optional package path. `toy test` takes both in
                // either order, because "the filter" and "the
                // package" are told apart by whether the argument
                // names something on disk — asking a person to
                // remember the order of two optional positionals is
                // the kind of thing a tool should absorb.
                let looks_like_a_path = Path::new(other).exists();
                if takes_subject && a.subject.is_none() && !looks_like_a_path {
                    a.subject = Some(other.to_string());
                } else {
                    a.path = PathBuf::from(other);
                }
            }
        }
        i += 1;
    }
    Ok(a)
}

/// `--format`: `json` makes the command's result one JSON document on
/// stdout and its diagnostics a JSON array on stderr. The same spelling
/// `compiler` and `interpreter` take.
/// `--format=`: `(json, short)`.
fn parse_format(value: &str) -> Result<(bool, bool), String> {
    match value {
        "json" => Ok((true, false)),
        "text" => Ok((false, false)),
        "short" => Ok((false, true)),
        other => Err(format!("--format expects `text`, `json` or `short`, got `{other}`")),
    }
}

/// Print a `--format=json` result. Pretty, like the diagnostics array,
/// so the two read the same when they share a terminal.
fn print_json(value: &serde_json::Value) {
    println!(
        "{}",
        serde_json::to_string_pretty(value).unwrap_or_else(|_| value.to_string())
    );
}

/// The flag as it would be typed to `compiler` / `interpreter`, for `-v`.
fn show_format(args: &Args) -> &'static str {
    if args.json { "--format=json " } else { "" }
}

/// The package `args` names, with the module roots assembled.
fn locate(args: &Args) -> Result<package::Package, String> {
    let stdlib = compiler::resolve_core_modules_dirs(Vec::new());
    // Every package reads the stdlib (the prelude, `String`); checked
    // without it, a program fails as if its own code were wrong.
    if let Some(problem) = compiler::stdlib_problem(&stdlib) {
        return Err(problem);
    }
    let mut pkg = package::find(&args.path, stdlib)?;
    // JSON diagnostics name files relative to the package, whatever
    // path the package was given as (LLM-TOOLING-PATHS).
    interpreter::set_diagnostic_root(Some(pkg.root.clone()));
    // Explicit `--core-modules` land after the package's own `src/`,
    // so they win — the same "later wins" rule the flag has when
    // passed to the compiler directly.
    pkg.module_roots.extend(args.extra_roots.iter().cloned());
    // B4: name the duplicates before the compiler has to. It reaches
    // them only when a *call* is resolved, which may be down a branch
    // this run never takes.
    if args.warn_collisions {
        let collisions = collide::scan(&pkg.module_roots);
        if !collisions.is_empty() {
            eprint!("{}", collide::render(&collisions));
        }
    }
    Ok(pkg)
}

fn show_roots(pkg: &package::Package) -> String {
    pkg.module_roots
        .iter()
        .map(|r| format!("--core-modules {}", r.display()))
        .collect::<Vec<_>>()
        .join(" ")
}

fn cmd_build(args: &Args) -> Result<(), String> {
    let pkg = locate(args)?;
    let backend = args.backend.unwrap_or(Backend::Aot);
    if backend != Backend::Aot {
        return Err(format!(
            "`toy build` produces an executable, so it needs the aot backend (got {backend:?})"
        ));
    }
    let profile = package::Profile::of(args.release);
    let out = args
        .output
        .clone()
        .unwrap_or_else(|| pkg.exe_path(profile));
    if let Some(parent) = out.parent() {
        pkg.ensure_dir(parent)?;
    }
    let mut options = CompilerOptions::new(pkg.entry.clone());
    options.display_name = Some(pkg.entry_display());
    options.output = Some(out.clone());
    options.emit = EmitKind::Executable;
    options.release = args.release;
    options.core_modules_dirs = pkg.module_roots.clone();
    options.link_cache_dir = Some(pkg.link_cache_dir());
    options.verbose = args.verbose;
    options.diagnostics_json = args.json;
    args.instrument(&mut options);
    if args.verbose {
        eprintln!(
            "toy: compiler {} {} {}{}{}{}{}-o {}",
            show_roots(&pkg),
            pkg.entry.display(),
            if args.release { "--release " } else { "" },
            args.codegen.map(|c| format!("--codegen={} ", c.name())).unwrap_or_default(),
            if args.compile_profile { "--profile=compile " } else { "" },
            args.show_heap_check(),
            show_format(args),
            out.display()
        );
    }
    let stamp = pkg.stamp_path(&out);
    let inputs = fresh::Inputs::collect(&pkg.entry, &pkg.module_roots, &build_flags(args, &out));
    // `--profile=compile` asks to watch a compile, so it always gets one.
    let up_to_date = !args.compile_profile && inputs.is_fresh(&stamp, &out);
    if up_to_date {
        if args.verbose {
            eprintln!("toy: `{}` is up to date", out.display());
        }
    } else {
        fresh::invalidate(&stamp);
        if args.compile_profile {
            frontend::compile_profile::enable();
        }
        let result = compiler::compile_file(&options);
        if let Some(recorded) = frontend::compile_profile::finish() {
            eprint!("{}", compiler::compile_profile::render(&recorded, &options, args.json));
        }
        result?;
        inputs.record(&stamp, &out);
    }
    if args.json {
        print_json(&serde_json::json!({
            "entry": pkg.entry.display().to_string(),
            "output": out.display().to_string(),
            "release": args.release,
            "up_to_date": up_to_date,
        }));
    } else {
        println!("{}", out.display());
    }
    Ok(())
}

/// The flags that make two builds of the same sources different
/// programs — what a build stamp has to agree on besides the files.
fn build_flags(args: &Args, out: &Path) -> Vec<String> {
    vec![
        format!("release={}", args.release),
        // AOT-LLVM: the backend changes the binary.
        format!("codegen={}", args.codegen.map(|c| c.name()).unwrap_or("default")),
        format!("heap-check={}", args.show_heap_check().trim_end()),
        format!("output={}", out.display()),
    ]
}

fn cmd_run(args: &Args) -> Result<(), String> {
    // The output of `run` is the program's own; there is no result of
    // the tool's to put in a document, and wrapping the program's
    // stdout would change what a redirect captures. `--format=json`
    // therefore reshapes only the diagnostics here (for a run as a
    // JSON document, `compiler --all-backends --format=json`).
    let pkg = locate(args)?;
    // `run` defaults to the IR VM: it is the fastest way to see output
    // for a small program (no `cc`), and the design says so.
    let backend = args.backend.unwrap_or(Backend::Vm);
    match backend {
        Backend::Aot => run_aot(args, &pkg),
        Backend::Jit | Backend::Vm | Backend::Tree => run_in_process(args, &pkg, backend),
        Backend::All => run_all_backends(args, &pkg),
    }
}

/// `toy run --backend all`: the three lanes on one program, and only a
/// disagreement reported (one line on stderr when they agree). The
/// cross-lane check this repository leans on, for a program with its
/// own modules -- `compiler --all-backends` alone takes a single file.
fn run_all_backends(args: &Args, pkg: &package::Package) -> Result<(), String> {
    if !args.program_args.is_empty() {
        return Err(
            "`--backend all` runs the program with no arguments on every lane; \
             drop the ones after `--`, or pick one backend"
                .to_string(),
        );
    }
    let source = read_entry(pkg)?;
    let filename = pkg.entry.to_string_lossy().into_owned();
    let mut options = CompilerOptions::new(pkg.entry.clone());
    options.display_name = Some(pkg.entry_display());
    options.release = args.release;
    options.core_modules_dirs = pkg.module_roots.clone();
    options.link_cache_dir = Some(pkg.link_cache_dir());
    options.diagnostics_json = args.json;
    if args.verbose {
        eprintln!(
            "toy: compiler {} {}{}{} --all-backends",
            show_roots(pkg),
            args.show_heap_check(),
            show_format(args),
            filename
        );
    }
    let heap_check = match args.heap_check {
        Some(HeapMode::Report) => compiler::all_backends::HeapCheckRun::Report,
        Some(HeapMode::Reuse) => compiler::all_backends::HeapCheckRun::Reuse(args.quarantine()),
        // Refused by `check_heap_flags`.
        Some(HeapMode::Poison) | None => compiler::all_backends::HeapCheckRun::Off,
    };
    let code = compiler::all_backends::run_with(
        &options,
        &source,
        &pkg.entry_display(),
        compiler::all_backends::ProfileMode::Off,
        heap_check,
        args.json,
    );
    process::exit(code);
}

fn run_aot(args: &Args, pkg: &package::Package) -> Result<(), String> {
    // `run` builds into its own scratch path so it cannot replace the
    // binary `build` left behind.
    let profile = package::Profile::of(args.release);
    let out = pkg.run_exe_path(profile);
    if let Some(parent) = out.parent() {
        pkg.ensure_dir(parent)?;
    }
    let mut options = CompilerOptions::new(pkg.entry.clone());
    options.display_name = Some(pkg.entry_display());
    options.output = Some(out.clone());
    options.release = args.release;
    options.core_modules_dirs = pkg.module_roots.clone();
    options.link_cache_dir = Some(pkg.link_cache_dir());
    options.verbose = args.verbose;
    options.diagnostics_json = args.json;
    args.instrument(&mut options);
    let stamp = pkg.stamp_path(&out);
    let inputs = fresh::Inputs::collect(&pkg.entry, &pkg.module_roots, &build_flags(args, &out));
    if !inputs.is_fresh(&stamp, &out) {
        fresh::invalidate(&stamp);
        compiler::compile_file(&options)?;
        inputs.record(&stamp, &out);
    }
    if args.verbose {
        eprintln!("toy: {} {}", out.display(), args.program_args.join(" "));
    }
    let mut cmd = std::process::Command::new(&out);
    // Report mode is read at run time; poison and reuse were built in.
    if args.heap_check == Some(HeapMode::Report) {
        cmd.env("TOY_HEAP_CHECK", "report");
    }
    let status = cmd
        .args(&args.program_args)
        .status()
        .map_err(|e| format!("cannot run `{}`: {e}", out.display()))?;
    process::exit(status.code().unwrap_or(1));
}

fn run_in_process(
    args: &Args,
    pkg: &package::Package,
    backend: Backend,
) -> Result<(), String> {
    let source = read_entry(pkg)?;
    let filename = pkg.entry.to_string_lossy().into_owned();
    if args.verbose {
        eprintln!(
            "toy: interpreter {} {}{}{} {}",
            show_roots(pkg),
            args.show_heap_check(),
            show_format(args),
            filename,
            args.program_args.join(" ")
        );
    }
    if backend == Backend::Jit {
        // The compiler-side JIT, which is the one that compiles rather
        // than falling back silently.
        let mut options = CompilerOptions::new(pkg.entry.clone());
        options.display_name = Some(pkg.entry_display());
        options.release = args.release;
        options.core_modules_dirs = pkg.module_roots.clone();
        options.verbose = args.verbose;
        options.diagnostics_json = args.json;
        let program = compiler::compile_to_jit_main_with_options(&source, &options)?;
        let code = program.run();
        process::exit(code as i32);
    }
    let mut options = RunOptions::default();
    options.core_modules_dirs = &pkg.module_roots;
    options.args = args.program_args.clone();
    options.diagnostics_json = args.json;
    options.entry_path = Some(pkg.entry.clone());
    // `tree` asks for the tree-walker, which `run_source` reaches by
    // way of the engine choice inside the interpreter; `vm` is the
    // default engine. Neither takes a flag here today, so `tree` is
    // recorded as an intent and served by the same entry point — see
    // the note in `USAGE`.
    // `run_source` has already reported the failure — as text or as
    // JSON — so passing its message on would print it a second time,
    // after the JSON array when that was asked for. `interpreter`
    // exits the same way.
    args.start_interpreter_heap_check();
    let result = interpreter::run_source(&source, &pkg.entry_display(), &options);
    if args.heap_check.is_some() {
        // stderr, as `interpreter --heap-check` prints it.
        eprint!("{}", interpreter::heap::heap_check_report());
    }
    let Ok(outcome) = result else {
        process::exit(1);
    };
    if let Some(code) = outcome.exit_code {
        process::exit(code);
    }
    Ok(())
}

/// `toy query KIND SUBJECT... [--in PATH]` (LLM-TOOLING #4): ask the
/// checked program about types, definitions, references and calls.
/// Several subjects are answered from one check, which is the point of
/// taking a list: the stdlib is loaded and checked once.
fn cmd_query(argv: &[String]) -> Result<(), String> {
    let Some((kind, rest)) = argv.split_first() else {
        return Err("usage: toy query type|def|refs|callers|callees SUBJECT... [--in PATH]".to_string());
    };
    let mut subjects: Vec<String> = Vec::new();
    let mut flags: Vec<String> = Vec::new();
    let mut place: Option<String> = None;
    let mut i = 0;
    while i < rest.len() {
        let arg = &rest[i];
        if arg == "--in" {
            place = rest.get(i + 1).cloned();
            i += 2;
            continue;
        }
        if arg.starts_with('-') {
            flags.push(arg.clone());
            if arg == "--core-modules"
                && let Some(v) = rest.get(i + 1)
            {
                flags.push(v.clone());
                i += 1;
            }
        } else {
            subjects.push(arg.clone());
        }
        i += 1;
    }
    if subjects.is_empty() {
        return Err(format!("toy query {kind}: nothing to ask about"));
    }
    // Where the package is: `--in`, else the file a position names.
    let by_position = matches!(kind.as_str(), "type" | "def" | "refs");
    let path = place.or_else(|| {
        by_position
            .then(|| subjects[0].rsplitn(3, ':').nth(2).map(str::to_string))
            .flatten()
    });
    if let Some(p) = path {
        flags.push(p);
    }
    let args = parse_args(&flags, false)?;
    let pkg = locate(&args)?;
    let source = read_entry(&pkg)?;
    let name = pkg.entry.to_string_lossy().into_owned();
    let mut session = compiler_core::CompilerSession::new();
    let mut program = session
        .parse_program_all_errors(&source, &name)
        .map_err(|errors| format!("{} parse error(s); `toy check` shows them", errors.len()))?;
    let mut types = rustc_hash::FxHashMap::default();
    let checked = interpreter::check_typing_with_types(
        &mut program,
        session.string_interner_mut(),
        Some(&source),
        Some(&name),
        &pkg.module_roots,
        &mut types,
    );
    let errors = checked.as_ref().err().map(Vec::len).unwrap_or(0);
    let index = interpreter::query::Index::new(&program, session.string_interner(), &types);
    let root = pkg.root.canonicalize().unwrap_or_else(|_| pkg.root.clone());
    let mut answers: Vec<serde_json::Value> =
        subjects.iter().map(|s| interpreter::query::answer(&index, kind, s)).collect();
    for a in &mut answers {
        interpreter::relativize_paths(a, &root);
    }
    if args.json {
        print_json(&serde_json::json!({
            "query": kind,
            "answers": answers,
            // Answers from a program with errors cover what checked.
            "type_errors": errors,
        }));
    } else {
        for a in &answers {
            print!("{}", render_answer(kind, a));
        }
        if errors > 0 {
            eprintln!("toy: the program has {errors} type error(s); answers cover what checked");
        }
    }
    Ok(())
}

/// One answer as text: a line per fact, `file:line:column` for places.
fn render_answer(kind: &str, a: &serde_json::Value) -> String {
    let place = |p: &serde_json::Value| {
        format!("{}:{}:{}", p["file"].as_str().unwrap_or("?"), p["line"], p["column"])
    };
    let subject = a["subject"].as_str().unwrap_or("?");
    if let Some(e) = a["error"].as_str() {
        return format!("{subject}: error: {e}\n");
    }
    match kind {
        "type" => format!("{subject}: {}\n", a["type"].as_str().unwrap_or("?")),
        "def" => format!(
            "{subject}: {} at {}\n",
            a["name"].as_str().unwrap_or("?"),
            if a["definition"].is_null() { "?".to_string() } else { place(&a["definition"]) }
        ),
        "refs" => {
            let mut out = format!("{subject}: {}\n", a["name"].as_str().unwrap_or("?"));
            for r in a["references"].as_array().into_iter().flatten() {
                out.push_str(&format!("  {}\n", place(r)));
            }
            out
        }
        _ => {
            let mut out = String::new();
            let arrow = if kind == "callees" { "->" } else { "<-" };
            for r in a["results"].as_array().into_iter().flatten() {
                out.push_str(&format!("{}\n", r["function"].as_str().unwrap_or("?")));
                for e in r[kind].as_array().into_iter().flatten() {
                    let who = e["function"].as_str().unwrap_or("(a call this cannot follow)");
                    out.push_str(&format!("  {arrow} {who} at {}\n", place(&e["at"])));
                }
            }
            out
        }
    }
}

/// `toy fix`: apply the machine-applicable suggestions, check again,
/// repeat. Fails (exit 1) while diagnostics remain, like `check`.
/// `toy verify` (SMT §10.3): inputs that make a function of the package
/// trap, found by an SMT solver and confirmed by running them. Exits 1
/// when a trap was found, so a script can gate on it.
fn cmd_verify(args: &Args) -> Result<(), String> {
    let Some(solver) = interpreter::verify::solver::locate() else {
        return Err(
            "toy verify needs an SMT solver: put `z3` on PATH or set TOY_SMT_SOLVER=/path/to/z3"
                .to_string(),
        );
    };
    let pkg = locate(args)?;
    let root = pkg.root.canonicalize().unwrap_or_else(|_| pkg.root.clone());
    let entry = pkg.entry.canonicalize().unwrap_or_else(|_| pkg.entry.clone());
    let canonical = |file: &str| Path::new(file).canonicalize().ok();
    // The entry (with `src/`) and each `tests/*.t`, as `toy test` sees
    // them: every test file is a program of its own. Each program
    // answers for the functions written in it, so a module the test
    // files share is analysed once, with the entry.
    let mut docs = Vec::new();
    let mut texts = String::new();
    let mut found = 0usize;
    let mut reports = Vec::new();
    for file in test_runner::discover(&pkg)? {
        let file = file.canonicalize().unwrap_or(file);
        let source = std::fs::read_to_string(&file)
            .map_err(|e| format!("cannot read `{}`: {e}", file.display()))?;
        let name = file.to_string_lossy().into_owned();
        let mut session = compiler_core::CompilerSession::new();
        let mut program = session.parse_program_all_errors(&source, &name).map_err(|errors| {
            format!("{}: {} parse error(s); `toy check` shows them", name, errors.len())
        })?;
        if let Err(errors) = interpreter::check_typing_diagnostics(
            &mut program,
            session.string_interner_mut(),
            Some(&source),
            Some(&name),
            &pkg.module_roots,
        ) {
            return Err(format!("{name}: {} type-check error(s); `toy check` shows them", errors.len()));
        }
        let is_entry = file == entry;
        let stdlib = args.stdlib && is_entry;
        let tests_dir = root.join("tests");
        let select = |_: &frontend::ast::Function, f: &str| match canonical(f) {
            Some(p) if is_entry => stdlib || (p.starts_with(&root) && !p.starts_with(&tests_dir)),
            Some(p) => p == file,
            None => stdlib,
        };
        let report = interpreter::verify::verify_program(
            &program,
            session.string_interner_mut(),
            &solver,
            &select,
            &interpreter::verify::VerifyOptions { inline: args.inline },
        )?;
        found += report.findings.len();
        if args.json {
            docs.push(report.to_json(&program));
        } else {
            texts.push_str(&report.to_text(&program));
        }
        reports.push(report);
    }
    if args.json {
        let mut doc = serde_json::json!({
            "solver": reports.first().map(|r| r.solver.clone()).unwrap_or_default(),
            "findings": docs.iter().flat_map(|d| d["findings"].as_array().cloned().unwrap_or_default()).collect::<Vec<_>>(),
            "functions": docs.iter().flat_map(|d| d["functions"].as_array().cloned().unwrap_or_default()).collect::<Vec<_>>(),
        });
        interpreter::relativize_paths(&mut doc, &root);
        print_json(&doc);
    } else {
        print!("{texts}");
        print!("{}", interpreter::verify::summary(&reports));
    }
    if found > 0 {
        process::exit(1);
    }
    Ok(())
}

fn cmd_fix(args: &Args) -> Result<(), String> {
    let pkg = locate(args)?;
    let mut outcome = fix::run(&pkg, args.dry_run)?;
    outcome.sort();
    let shown = |p: &Path| {
        p.strip_prefix(&pkg.root).unwrap_or(p).to_string_lossy().into_owned()
    };
    if args.json {
        let applied: Vec<serde_json::Value> = outcome
            .applied
            .iter()
            .map(|a| {
                serde_json::json!({
                    "file": shown(&a.file),
                    "line": a.line,
                    "column": a.column,
                    "written": a.written,
                    "replacement": a.replacement,
                    "code": a.code,
                    "message": a.message,
                })
            })
            .collect();
        print_json(&serde_json::json!({
            "ok": outcome.remaining.iter().all(|d| d.severity.as_str() != "error"),
            "dry_run": args.dry_run,
            "rounds": outcome.rounds,
            "applied": applied,
            "outside_package": outcome.outside,
            "remaining": interpreter::diagnostics_json(&outcome.remaining),
        }));
    } else {
        let verb = if args.dry_run { "would apply" } else { "applied" };
        for a in &outcome.applied {
            println!(
                "{}:{}:{}: [{}] `{}` -> `{}` ({})",
                shown(&a.file),
                a.line,
                a.column,
                a.code,
                a.written,
                a.replacement,
                a.message
            );
        }
        for o in &outcome.outside {
            println!("not applied (outside the package): {o}");
        }
        if args.dry_run {
            // Every round ran on a copy; the package is untouched.
            println!(
                "{verb} {} edit(s) in {} round(s); nothing written; {} diagnostic(s) would remain",
                outcome.applied.len(),
                outcome.rounds,
                outcome.remaining.len()
            );
        } else {
            println!(
                "{verb} {} edit(s) in {} round(s); {} diagnostic(s) remain",
                outcome.applied.len(),
                outcome.rounds,
                outcome.remaining.len()
            );
            if !outcome.remaining.is_empty() {
                println!("run `toy check` to see them");
            }
        }
    }
    let errors = outcome.remaining.iter().filter(|d| d.severity.as_str() == "error").count();
    if errors > 0 {
        return Err(format!("{errors} error(s) remain after fixing"));
    }
    Ok(())
}

fn cmd_check(args: &Args) -> Result<(), String> {
    // LLM-TOOLING #7: where a slow check spends its time, the same
    // report `toy build --profile=compile` gives (the phases stop at
    // lowering; `--backend vm` stops at the type checker).
    if !args.compile_profile {
        return check_package(args);
    }
    frontend::compile_profile::enable();
    let result = check_package(args);
    if let Some(recorded) = frontend::compile_profile::finish() {
        let pkg = locate(args)?;
        let mut options = CompilerOptions::new(pkg.entry.clone());
        options.emit = EmitKind::Ir;
        options.core_modules_dirs = pkg.module_roots.clone();
        eprint!("{}", compiler::compile_profile::render(&recorded, &options, args.json));
    }
    result
}

fn check_package(args: &Args) -> Result<(), String> {
    if args.backend == Some(Backend::All) {
        return Err(
            "`toy check` answers for one lane (aot lowers too, vm stops at the type \
             checker); `--backend all` is for `toy run`"
                .to_string(),
        );
    }
    let pkg = locate(args)?;
    let source = read_entry(&pkg)?;
    let name = pkg.entry.to_string_lossy().into_owned();
    // Default: check the way the AOT lane would, which means type
    // checking *and* lowering. The compiler MVP refuses shapes the
    // type checker accepts (a compound-returning method in expression
    // position, a `match` scrutinee that is a call), and a `check`
    // that misses them tells the user their program is fine right up
    // until they build it. `--backend vm` asks the cheaper question.
    let lower_too = !matches!(args.backend, Some(Backend::Vm) | Some(Backend::Tree));
    if args.verbose {
        eprintln!(
            "toy: {} {} {}{}",
            if lower_too { "compiler --emit ir" } else { "interpreter --check" },
            show_roots(&pkg),
            show_format(args),
            pkg.entry.display()
        );
    }
    let mut session = compiler_core::CompilerSession::new();
    let mut program = match session.parse_program_all_errors(&source, &name) {
        Ok(program) => program,
        Err(_) => {
            let diagnostics =
                interpreter::diagnose_parse_failure(&source, &name, &pkg.module_roots);
            if args.json {
                interpreter::emit_diagnostics_json(&diagnostics);
            } else if args.short {
                eprint!("{}", interpreter::diagnostics_short(&diagnostics));
            } else {
                interpreter::display_diagnostics(&source, &name, &diagnostics);
            }
            return Err(interpreter::parse_failure_summary(&diagnostics));
        }
    };
    if args.json {
        interpreter::check_typing_diagnostics(
            &mut program,
            session.string_interner_mut(),
            Some(&source),
            Some(&name),
            &pkg.module_roots,
        )
        .map_err(|diagnostics| {
            interpreter::emit_diagnostics_json(&diagnostics);
            format!("{} type-check error(s)", diagnostics.len())
        })?;
    } else if args.short {
        let warnings = interpreter::check_typing_diagnostics(
            &mut program,
            session.string_interner_mut(),
            Some(&source),
            Some(&name),
            &pkg.module_roots,
        )
        .map_err(|diagnostics| {
            eprint!("{}", interpreter::diagnostics_short(&diagnostics));
            format!("{} type-check error(s)", diagnostics.len())
        })?;
        eprint!("{}", interpreter::diagnostics_short(&warnings));
    } else {
        interpreter::check_typing_with_core_modules(
            &mut program,
            session.string_interner_mut(),
            Some(&source),
            Some(&name),
            &pkg.module_roots,
        )
        .map_err(|errors| errors.join("\n"))?;
    }
    if lower_too {
        let mut options = compiler::options::CompilerOptions::new(pkg.entry.clone());
        options.release = args.release;
        options.core_modules_dirs = pkg.module_roots.clone();
        let contract_msgs =
            compiler_lower::ContractMessages::intern(session.string_interner_mut());
        // The IR is discarded: the question is whether it can be
        // built, not what it says. `--emit ir` is the same work with
        // the answer kept.
        compiler::codegen::emit_ir_text(&program, session.string_interner(), &contract_msgs, &options)?;
    }
    if args.json {
        print_json(&serde_json::json!({
            "ok": true,
            "entry": name,
            "lowered": lower_too,
        }));
    } else {
        println!("ok: {name}");
    }
    Ok(())
}

/// `toy test --check [--seed=N]`: property-check every contracted
/// function the entry reaches -- its own and its modules' -- by
/// generating inputs that satisfy `requires` and checking `ensures`,
/// and report the minimal counterexample of any that fails. The same
/// report `interpreter --check` prints, against the package's roots.
fn check_contracts(args: &Args) -> Result<(), String> {
    if args.json {
        return Err("`toy test --check` reports as text only (no --format=json yet)".to_string());
    }
    if args.subject.is_some() || args.list_only || args.bless {
        return Err("`toy test --check` takes no filter, --list or --bless".to_string());
    }
    if matches!(args.backend, Some(b) if b != Backend::Vm) {
        return Err("`toy test --check` runs on the IR VM; drop --backend".to_string());
    }
    let pkg = locate(args)?;
    let source = read_entry(&pkg)?;
    let filename = pkg.entry.to_string_lossy().into_owned();
    if args.verbose {
        let seed = args.seed.map(|s| format!(" --seed=0x{s:x}")).unwrap_or_default();
        eprintln!("toy: interpreter {} --check{seed} {}", show_roots(&pkg), filename);
    }
    let mut options = RunOptions::default();
    options.core_modules_dirs = &pkg.module_roots;
    let code = interpreter::property::report(
        &source,
        &filename,
        &options,
        args.seed,
        "toy test --check",
    );
    process::exit(code);
}

/// `toy new <DIR>`: a package in a directory that does not exist yet.
fn cmd_new(args: &Args) -> Result<(), String> {
    // The directory does not exist, so the argument parser files it
    // as the subject rather than the path.
    let dir = match &args.subject {
        Some(d) => PathBuf::from(d),
        None if args.path != Path::new(".") => args.path.clone(),
        None => return Err("`toy new` needs a directory to create: toy new <DIR>".to_string()),
    };
    scaffold::run(
        &dir,
        &scaffold::Options { in_place: false, verbose: args.verbose, json: args.json },
    )
}

/// `toy init [DIR]`: the same package, laid into an existing directory
/// (the current one by default).
fn cmd_init(args: &Args) -> Result<(), String> {
    scaffold::run(
        &args.path,
        &scaffold::Options { in_place: true, verbose: args.verbose, json: args.json },
    )
}

fn cmd_clean(args: &Args) -> Result<(), String> {
    // No collision pre-check: removing output does not depend on what
    // the program means, and a warning here would be noise on the one
    // command that reads no source.
    let stdlib = compiler::resolve_core_modules_dirs(Vec::new());
    let pkg = package::find(&args.path, stdlib)?;
    clean::run(
        &pkg,
        &clean::Options { all: args.all, verbose: args.verbose, json: args.json },
    )
}

fn cmd_test(args: &Args) -> Result<(), String> {
    if args.check_contracts {
        return check_contracts(args);
    }
    let all_lanes = args.backend == Some(Backend::All);
    if all_lanes && args.bless {
        return Err(
            "`--bless` records the golden files once; run it on one lane, \
             not with `--backend all`"
                .to_string(),
        );
    }
    if matches!(args.backend, Some(Backend::Jit) | Some(Backend::Tree)) {
        return Err("`toy test` runs on aot, vm, or both (`--backend all`)".to_string());
    }
    let pkg = locate(args)?;
    // TEST-PARALLEL X4: the IR VM lane runs inside this process, so
    // `assert_golden` reads this variable from *here*. Rust makes
    // `set_var` unsafe because it is unsound once a second thread
    // exists, so it is set at the top of the command, before the
    // runner has spawned anything.
    if args.bless {
        unsafe { std::env::set_var("TOY_BLESS", "1") };
    }
    let opts = test_runner::Options {
        filter: args.subject.clone(),
        list_only: args.list_only,
        format: if args.json {
            test_runner::Format::Json
        } else {
            test_runner::Format::Text
        },
        verbose: args.verbose,
        diagnostics_json: args.json,
        // AOT is the default here for the reason TEST_TOOL gives: the
        // lane that ships is the one worth testing, and the bugs a
        // real program hits are backend-specific. `--backend vm` runs
        // them on the IR VM instead, which reports *every* failure in
        // one pass rather than stopping at the first.
        aot: !matches!(args.backend, Some(Backend::Vm) | Some(Backend::Tree)),
        // TEST-TOOL T4 / TEST-PARALLEL P6: both lanes, disagreements
        // reported (`assert_consistent` for toylang programs).
        all_lanes,
        release: args.release,
        codegen: args.codegen,
        bless: args.bless,
        // `--bless` records golden files, so two tests writing the
        // same path at once would leave whichever won (D5). Recording
        // is a rare, deliberate act; it does not need the parallelism.
        jobs: if args.bless { 1 } else { args.jobs.unwrap_or_else(default_jobs) },
        heap_check: match args.heap_check {
            Some(HeapMode::Poison) => test_runner::HeapCheck::Poison,
            Some(HeapMode::Reuse) => test_runner::HeapCheck::Reuse(args.quarantine()),
            // Report is refused by `check_heap_flags`.
            Some(HeapMode::Report) | None => test_runner::HeapCheck::Off,
        },
    };
    test_runner::run(&pkg, &opts)
}

fn parse_jobs(text: &str) -> Result<usize, String> {
    let n: usize = text
        .parse()
        .map_err(|_| format!("-j needs a number, not `{text}`"))?;
    if n == 0 {
        return Err("-j needs at least 1 job".to_string());
    }
    Ok(n)
}

/// One worker per core unless told otherwise.
fn default_jobs() -> usize {
    std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(1)
}

fn cmd_api(args: &Args) -> Result<(), String> {
    let subject = args
        .subject
        .as_ref()
        .ok_or("`toy api` needs a module file, e.g. `toy api src/record.t`")?;
    let pkg = locate(args)?;
    // Resolve the module relative to the package first, then as given.
    let path = {
        let in_pkg = pkg.root.join(subject);
        if in_pkg.is_file() { in_pkg } else { PathBuf::from(subject) }
    };
    let source = std::fs::read_to_string(&path)
        .map_err(|e| format!("cannot read `{}`: {e}", path.display()))?;
    let mut session = compiler_core::CompilerSession::new();
    let program = session
        .parse_program_all_errors(&source, &path.to_string_lossy())
        .map_err(|errors| format!("{} parse error(s)", errors.len()))?;
    if args.json {
        let items = frontend::api::items(&program, session.string_interner(), Some(&source));
        print_json(&serde_json::json!({
            "file": path.display().to_string(),
            "items": items,
        }));
    } else {
        print!(
            "{}",
            frontend::api::render(&program, session.string_interner(), Some(&source))
        );
    }
    Ok(())
}

fn cmd_effects(args: &Args) -> Result<(), String> {
    let pkg = locate(args)?;
    let source = read_entry(&pkg)?;
    if args.verbose {
        eprintln!(
            "toy: interpreter --effects {} {}{}",
            show_roots(&pkg),
            show_format(args),
            pkg.entry.display()
        );
    }
    // BUILD-TOOL §1 hole 3: `--effects` used to drop `--core-modules`
    // and fall back to the default root, so it could not be used on a
    // program with modules of its own. Here the roots are the
    // package's, like every other command.
    let mut options = RunOptions::default();
    options.core_modules_dirs = &pkg.module_roots;
    options.diagnostics_json = args.json;
    let listing =
        interpreter::effects_from_source(&source, &pkg.entry.to_string_lossy(), &options)?;
    if args.json {
        // `pure` is the text listing's word for the empty set; the
        // document says it with an empty list, so a reader tests one
        // thing rather than two.
        let entries: Vec<serde_json::Value> = listing
            .iter()
            .map(|f| {
                let effects: Vec<&str> = f.effects.iter().map(|e| e.name()).collect();
                serde_json::json!({ "name": f.name, "effects": effects })
            })
            .collect();
        print_json(&serde_json::Value::Array(entries));
        return Ok(());
    }
    let width = listing.iter().map(|f| f.name.chars().count()).max().unwrap_or(0);
    for entry in &listing {
        println!("{:width$}  {}", entry.name, entry.effects, width = width);
    }
    Ok(())
}

fn cmd_explain(args: &Args) -> Result<(), String> {
    match &args.subject {
        Some(code) => match frontend::explain::explain(code) {
            Some(text) if args.json => {
                let code = code.to_ascii_uppercase();
                let summary = frontend::explain::summaries()
                    .into_iter()
                    .find(|(c, _)| *c == code)
                    .map(|(_, s)| s);
                print_json(&serde_json::json!({
                    "code": code,
                    "summary": summary,
                    "text": text,
                }));
                Ok(())
            }
            Some(text) => {
                println!("{text}");
                Ok(())
            }
            None => Err(format!(
                "no such diagnostic code: {code}\n  \
                 run `toy explain` with no argument to list them"
            )),
        },
        None if args.json => {
            let entries: Vec<serde_json::Value> = frontend::explain::summaries()
                .into_iter()
                .map(|(code, summary)| serde_json::json!({ "code": code, "summary": summary }))
                .collect();
            print_json(&serde_json::Value::Array(entries));
            Ok(())
        }
        None => {
            println!("diagnostic codes (use `toy explain <CODE>` for details):");
            for (code, summary) in frontend::explain::summaries() {
                println!("  {code}  {summary}");
            }
            Ok(())
        }
    }
}

fn read_entry(pkg: &package::Package) -> Result<String, String> {
    std::fs::read_to_string(&pkg.entry)
        .map_err(|e| format!("cannot read `{}`: {e}", pkg.entry.display()))
}

