//! Running bash: where it is, how a command line becomes an argv, and the
//! one function that runs a script and collects what it printed.

use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

/// How long one script — an environment value, a setup, a command's words —
/// may run before it is killed. Long enough for a `$(…)` that asks a password
/// manager and waits for the user to answer.
pub const TIMEOUT: Duration = Duration::from_secs(60);

/// The flags a value or a command is read with: stop at the first failure,
/// no unset names — a command written against a variable that may not be
/// there says `${NAME:-}`, bash's own syntax — and no globbing, so a `*` in
/// an unquoted value never reaches the filesystem.
pub const STRICT: &str = "-euf";

/// The oldest bash that runs what harmonium writes: before 4.4, `set -u`
/// calls an empty array unbound, and `"${FLAGS[@]}"` with no flags fails.
pub const MIN_BASH: (u32, u32) = (4, 4);

/// Where bash is, found once: the first on harmonium's own `PATH`, then in
/// the places the system knows of besides, that is at least [`MIN_BASH`].
///
/// Not the name `bash`, because the environment being resolved is handed to
/// the process that runs it: a value that sets `PATH` — a perfectly
/// reasonable thing to set — would otherwise leave every value after it
/// unable to find the shell that resolves it.
pub fn bash_path() -> &'static str {
    found_bash().as_ref().map_or("/bin/bash", String::as_str)
}

/// Why harmonium can't run its commands, if it can't: no bash new enough.
pub fn bash_problem() -> Option<String> {
    found_bash().is_none().then(|| {
        format!(
            "Harmonium runs commands with bash {}.{} or newer, and found none{}. {}",
            MIN_BASH.0,
            MIN_BASH.1,
            if Path::new("/bin/bash").is_file() { " (/bin/bash is older)" } else { "" },
            crate::platform::INSTALL_BASH,
        )
    })
}

fn found_bash() -> &'static Option<String> {
    static FOUND: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();
    FOUND.get_or_init(|| {
        let on_path = std::env::var_os("PATH")
            .map(|paths| std::env::split_paths(&paths).collect::<Vec<_>>())
            .unwrap_or_default();
        on_path
            .into_iter()
            .chain(crate::platform::BASH_DIRS.iter().map(PathBuf::from))
            .map(|dir| dir.join("bash"))
            .filter(|candidate| candidate.is_file())
            .find(|candidate| bash_version(candidate).is_some_and(|version| version >= MIN_BASH))
            .map(|candidate| candidate.to_string_lossy().into_owned())
    })
}

/// The major and minor version of the bash at `path`.
fn bash_version(path: &Path) -> Option<(u32, u32)> {
    let output = Command::new(path)
        .args(["-c", "echo ${BASH_VERSINFO[0]} ${BASH_VERSINFO[1]}"])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    let text = String::from_utf8(output.stdout).ok()?;
    let mut words = text.split_whitespace().map(|word| word.parse::<u32>().ok());
    Some((words.next()??, words.next()??))
}

/// How `command` — a command line as the user wrote it — is run: the
/// program and the arguments up to where the caller's own are appended as
/// `"$@"`. Bash reads it with [`STRICT`], with the environment already in
/// place and `prelude` — array declarations, see `launch::ResolvedEnv` —
/// ahead of it.
///
/// Nothing is rewritten on the way. Whether `$NAME` becomes one argument or
/// several is bash's business, decided by the quoting where the command
/// names it — `"$MODEL"` for one, `"${FLAGS[@]}"` for each element of an
/// array. `"$@"` carries what the caller appends: the task on a first spawn,
/// the prompt for the planner.
pub fn bash_command(prelude: &str, command: &str) -> Vec<String> {
    vec![
        bash_path().to_string(),
        STRICT.into(),
        "-c".into(),
        format!("{prelude}{command} \"$@\""),
        "bash".into(),
    ]
}

/// `word` quoted for a POSIX shell, so it is read back as exactly one word.
pub fn quote(word: &str) -> String {
    // `try_quote` only refuses a NUL, which no argument or path can hold.
    shlex::try_quote(word).map_or_else(|_| word.to_string(), |quoted| quoted.into_owned())
}

/// `/bin/sh -c` printing the file at `history` into the terminal, then
/// `exec`ing `argv` in its place — so a new session or shell starts below
/// what was on the screen before, and is still the PTY's own child: its pid
/// is what a tab's working directory is read from.
///
/// `;` rather than `&&`: a `cat` that fails or is interrupted must not take
/// the session down with it. `remove` deletes the file once it is printed,
/// for a hand-off that is read once.
pub fn replay_then(history: &Path, argv: &[String], remove: bool) -> Vec<String> {
    let path = quote(&history.to_string_lossy());
    let command = argv
        .iter()
        .map(|word| quote(word))
        .collect::<Vec<_>>()
        .join(" ");
    let remove = if remove {
        format!("rm -f {path}; ")
    } else {
        String::new()
    };
    vec![
        "/bin/sh".to_string(),
        "-c".to_string(),
        format!("cat {path} 2>/dev/null; {remove}exec {command}"),
    ]
}

/// Run `script` with bash and `flags`, with `vars` added to the environment
/// and `workdir` as its working directory, and return what it printed.
///
/// `Err` is one line for a status bar or a log: the exit status and the
/// first line bash wrote to stderr. Both pipes are drained while the script
/// runs, so one that prints more than a pipe holds is not stalled into its
/// timeout; and stdin is closed, so one that asks a question gets an
/// end-of-file rather than waiting for an answer nobody can type.
pub fn run_bash(
    flags: &str,
    script: &str,
    vars: &[(String, String)],
    workdir: Option<&Path>,
) -> Result<String, String> {
    let mut command = Command::new(bash_path());
    command
        .arg(flags)
        .arg("-c")
        .arg(script)
        .envs(vars.iter().map(|(name, value)| (name, value)))
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if let Some(workdir) = workdir.filter(|path| path.is_dir()) {
        command.current_dir(workdir);
    }
    let mut child = command.spawn().map_err(|error| error.to_string())?;
    // Each pipe is read on a thread of its own into a buffer the caller
    // can take at any time, with a flag for having reached its end.
    type Collected = std::sync::Arc<std::sync::Mutex<(Vec<u8>, bool)>>;
    let drain = |pipe: Option<Box<dyn Read + Send>>| -> Collected {
        let collected: Collected = Default::default();
        let writer = collected.clone();
        std::thread::spawn(move || {
            let Some(mut pipe) = pipe else {
                writer.lock().unwrap().1 = true;
                return;
            };
            let mut chunk = [0u8; 8192];
            loop {
                match pipe.read(&mut chunk) {
                    Ok(0) | Err(_) => break,
                    Ok(read) => writer.lock().unwrap().0.extend_from_slice(&chunk[..read]),
                }
            }
            writer.lock().unwrap().1 = true;
        });
        collected
    };
    let stdout = drain(
        child
            .stdout
            .take()
            .map(|pipe| Box::new(pipe) as Box<dyn Read + Send>),
    );
    let stderr = drain(
        child
            .stderr
            .take()
            .map(|pipe| Box::new(pipe) as Box<dyn Read + Send>),
    );

    let deadline = Instant::now() + TIMEOUT;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if Instant::now() >= deadline => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!("ran longer than {}s", TIMEOUT.as_secs()));
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(5)),
            Err(error) => return Err(error.to_string()),
        }
    };
    // A process the script started in the background can keep a pipe open
    // after the script itself has exited. What the script printed is in by
    // then; the rest is not waited for past a moment.
    let collect = |collected: Collected| {
        let until = Instant::now() + Duration::from_millis(200);
        while !collected.lock().unwrap().1 && Instant::now() < until {
            std::thread::sleep(Duration::from_millis(5));
        }
        let bytes = std::mem::take(&mut collected.lock().unwrap().0);
        String::from_utf8_lossy(&bytes).into_owned()
    };
    let stdout = collect(stdout);
    if status.success() {
        return Ok(stdout);
    }
    let stderr = collect(stderr);
    let code = status.code().unwrap_or(-1);
    Err(if stderr.trim().is_empty() {
        format!("exited {code}")
    } else {
        format!("exited {code} — {}", crate::text::first_line(&stderr, 120))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// More than a pipe buffer holds, on both pipes: drained as it is
    /// written rather than after the exit the writes are blocking.
    #[test]
    fn a_script_printing_a_lot_is_not_stalled() {
        let started = Instant::now();
        let out = run_bash(
            STRICT,
            "head -c 1000000 /dev/zero | tr '\\0' x; head -c 1000000 /dev/zero >&2",
            &[],
            None,
        )
        .unwrap();
        assert_eq!(out.len(), 1_000_000);
        assert!(started.elapsed() < Duration::from_secs(10));
    }

    /// A daemon started by the script holds the pipes open; the script's
    /// own answer still comes back when the script exits.
    #[test]
    fn a_background_process_does_not_hold_the_answer() {
        let started = Instant::now();
        let out = run_bash(STRICT, "sleep 5 & printf done", &[], None).unwrap();
        assert_eq!(out, "done");
        assert!(started.elapsed() < Duration::from_secs(3));
    }

    #[test]
    fn a_failure_says_why_in_one_line() {
        let error =
            run_bash(STRICT, "echo first >&2; echo second >&2; exit 3", &[], None).unwrap_err();
        assert_eq!(error, "exited 3 — first");
        assert_eq!(
            run_bash(STRICT, "exit 4", &[], None).unwrap_err(),
            "exited 4"
        );
        // Strict: an unset name is an error.
        assert!(run_bash(STRICT, "echo $UNSET_FOR_SURE", &[], None).is_err());
        let vars = [("GIVEN".to_string(), "v".to_string())];
        assert_eq!(
            run_bash(STRICT, "printf %s \"$GIVEN\"", &vars, None).unwrap(),
            "v"
        );
    }

    #[test]
    fn a_replay_runs_the_program_after_the_file() {
        let dir = std::env::temp_dir().join(format!("harmonium-replay-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let history = dir.join("it's here.txt");
        std::fs::write(&history, "before\n").unwrap();
        let argv = replay_then(
            &history,
            &["printf".into(), "%s|".into(), "a b".into()],
            true,
        );
        let out = Command::new(&argv[0]).args(&argv[1..]).output().unwrap();
        assert_eq!(String::from_utf8(out.stdout).unwrap(), "before\na b|");
        assert!(!history.exists(), "a hand-off is read once");
        let _ = std::fs::remove_dir_all(dir);
    }
}
