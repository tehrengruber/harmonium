//! The app's end of `harmonium-math`: one process for the whole app,
//! started when the first formula is to be typeset and again whenever one
//! ends it.
//!
//! It runs under [`MEMORY_LIMIT`] and [`CPU_SECONDS`] (see
//! `platform::limit`), with an empty environment, and each
//! formula gets [`TIMEOUT`]: one that takes longer is ended with the process
//! and shown as its source. Its CPU limit is the process's, not a formula's,
//! so a long-lived one is ended now and then for nothing and started afresh.
//!
//! Calls block: they belong on a thread of their own.

use std::io::{self, BufReader, BufWriter};
use std::path::PathBuf;
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::time::Duration;

use super::protocol::{self, Request, Typeset};

/// The process's address space: typesetting a formula takes a few dozen MB;
/// one that asks for more is built to.
pub const MEMORY_LIMIT: u64 = 1 << 30;

/// The process's CPU time before the kernel ends it.
pub const CPU_SECONDS: u64 = 60;

/// How long a formula may take, from asking to the first byte of the answer.
/// A long one takes a few dozen milliseconds; this leaves room for a
/// process's start, which loads the fonts.
pub const TIMEOUT: Duration = Duration::from_secs(3);

struct Process {
    child: Child,
    input: BufWriter<ChildStdin>,
    output: BufReader<ChildStdout>,
}

impl Drop for Process {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[derive(Default)]
pub struct Typesetter {
    process: Option<Process>,
    /// `harmonium-math` is not there to start.
    missing: bool,
}

/// Why a formula was not typeset.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Failure {
    /// This formula: it is not one mitex or Typst can read, or it ended the
    /// process or ran out of time.
    Formula,
    /// No formula will be: `harmonium-math` cannot be started.
    Unavailable,
}

impl Typesetter {
    pub fn typeset(&mut self, request: &Request) -> Result<Typeset, Failure> {
        if !request.fits() {
            return Err(Failure::Formula);
        }
        let mut process = match self.process.take() {
            Some(process) => process,
            None => self.spawn()?,
        };
        match ask(&mut process, request) {
            Ok(Some(typeset)) => {
                self.process = Some(process);
                Ok(typeset)
            }
            Ok(None) => {
                self.process = Some(process);
                Err(Failure::Formula)
            }
            // It died, ran out of time, or said something it should not
            // have: dropped, which ends it.
            Err(_) => Err(Failure::Formula),
        }
    }

    fn spawn(&mut self) -> Result<Process, Failure> {
        if self.missing {
            return Err(Failure::Unavailable);
        }
        let mut command = match typesetter_path() {
            Ok(path) => Command::new(path),
            Err(_) => {
                self.missing = true;
                return Err(Failure::Unavailable);
            }
        };
        command
            .env_clear()
            // Typst would otherwise start a thread a core for a formula
            // that needs one.
            .env("RAYON_NUM_THREADS", "1")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        crate::platform::limit(&mut command, MEMORY_LIMIT, CPU_SECONDS);
        match command.spawn() {
            Ok(mut child) => {
                let input = BufWriter::new(child.stdin.take().expect("piped"));
                let output = BufReader::new(child.stdout.take().expect("piped"));
                Ok(Process {
                    child,
                    input,
                    output,
                })
            }
            Err(error) => {
                if error.kind() == io::ErrorKind::NotFound {
                    self.missing = true;
                    return Err(Failure::Unavailable);
                }
                Err(Failure::Formula)
            }
        }
    }
}

fn ask(process: &mut Process, request: &Request) -> io::Result<Option<Typeset>> {
    // Anything left over from the last answer is more than it was to say.
    if !process.output.buffer().is_empty() {
        return Err(io::Error::other("an answer too long"));
    }
    protocol::write_request(&mut process.input, request)?;
    crate::platform::wait_readable(process.output.get_ref(), TIMEOUT)?;
    // Once it starts answering, Typst is done with the formula: the rest
    // follows without waiting on it.
    protocol::read_typeset(&mut process.output)
}

/// `harmonium-math`, installed beside the app. Tests run from somewhere
/// under the directory cargo puts it in.
fn typesetter_path() -> io::Result<PathBuf> {
    let exe = std::env::current_exe()?;
    let beside = exe.with_file_name("harmonium-math");
    if cfg!(test) && !beside.exists() {
        if let Some(found) = exe
            .ancestors()
            .skip(1)
            .take(5)
            .map(|dir| dir.join("harmonium-math"))
            .find(|path| path.is_file())
        {
            return Ok(found);
        }
    }
    if !beside.is_file() {
        return Err(io::Error::from(io::ErrorKind::NotFound));
    }
    Ok(beside)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request(tex: &str) -> Request {
        Request {
            tex: tex.into(),
            display: false,
            size: 20.,
            rgba: [0, 0, 0, 255],
        }
    }

    #[test]
    fn formulas_come_back_as_pixels() {
        let mut typesetter = Typesetter::default();
        let typeset = typesetter.typeset(&request(r"\sum_{i=0}^n x_i")).unwrap();
        assert_eq!(
            typeset.bgra.len(),
            typeset.width as usize * typeset.height as usize * 4
        );
        // Again, from the same process.
        typesetter.typeset(&request(r"\alpha")).unwrap();
        assert_eq!(
            typesetter.typeset(&request(r"\begin{nonsense}")),
            Err(Failure::Formula)
        );
        typesetter.typeset(&request(r"\beta")).unwrap();
    }

    /// A formula that never ends is ended, and only it fails.
    #[test]
    fn a_formula_that_spins_is_only_that_formula() {
        let mut typesetter = Typesetter::default();
        typesetter.typeset(&request("x")).unwrap();
        let spin = r"\def\a{\a\a}\a";
        let started = std::time::Instant::now();
        assert_eq!(typesetter.typeset(&request(spin)), Err(Failure::Formula));
        assert!(started.elapsed() < TIMEOUT + Duration::from_secs(2));
        typesetter.typeset(&request("y")).unwrap();
    }
}
