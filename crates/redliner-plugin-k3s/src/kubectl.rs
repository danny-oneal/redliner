//! Running `kubectl` and the other tools. Whatever they print goes to stderr,
//! which redliner shows; stdout is only for the reply.

use std::io::{self, Write};
use std::process::{Command, Stdio};

use crate::K3sError;

/// The `kubectl` to run, with the flags every call needs.
pub struct Kubectl {
    program: &'static str,
    prefix: Vec<String>,
}

impl Kubectl {
    /// `kubectl`, or the one inside the `k3s` binary, as `redliner kube` does.
    pub fn find(context: Option<&str>) -> Result<Self, K3sError> {
        for (program, mut prefix) in [("kubectl", vec![]), ("k3s", vec!["kubectl".to_string()])] {
            let mut probe = Command::new(program);
            probe.args(&prefix).args(["version", "--client"]);
            match output(&mut probe, None) {
                Err(K3sError::Spawn { source, .. }) if source.kind() == io::ErrorKind::NotFound => continue,
                Err(e) => return Err(e),
                Ok(_) => {}
            }
            prefix.extend(context.map(|c| format!("--context={c}")));
            return Ok(Self { program, prefix });
        }
        Err(K3sError::NoKubectl)
    }

    fn command(&self, args: &[&str]) -> Command {
        let mut cmd = Command::new(self.program);
        cmd.args(&self.prefix).args(args);
        cmd
    }

    /// Runs it and returns what it printed.
    pub fn output(&self, args: &[&str]) -> Result<Vec<u8>, K3sError> {
        output(&mut self.command(args), None)
    }

    /// Fails unless the user may do `action`.
    pub fn may(&self, action: &str) -> Result<(), K3sError> {
        let mut cmd = self.command(&["auth", "can-i"]);
        cmd.args(action.split(' '));
        let out = cmd.stdin(Stdio::null()).output().map_err(|e| spawn_error(&cmd, e))?;
        if out.status.success() {
            return Ok(());
        }
        if out.stdout.starts_with(b"no") {
            return Err(K3sError::Denied(action.to_string()));
        }
        // An unreachable cluster makes it repeat itself; the last line says it.
        let why = String::from_utf8_lossy(&out.stderr);
        let why = why.trim().lines().next_back().map_or_else(|| out.status.to_string(), String::from);
        Err(K3sError::Tool { command: line(&cmd), why })
    }

    /// Runs it with `input` on stdin.
    pub fn feed(&self, args: &[&str], input: &str) -> Result<(), K3sError> {
        output(&mut self.command(args), Some(input)).map(drop)
    }

    /// Runs it, letting the user see its output.
    pub fn show(&self, args: &[&str]) -> Result<(), K3sError> {
        show(&mut self.command(args))
    }

    /// A command for the user to type.
    pub fn typed(&self, args: &str) -> String {
        let words: Vec<&str> = [self.program].into_iter().chain(self.prefix.iter().map(String::as_str)).collect();
        format!("{} {args}", words.join(" "))
    }
}

/// Runs a tool and returns its stdout; its stderr becomes the error.
pub fn output(cmd: &mut Command, input: Option<&str>) -> Result<Vec<u8>, K3sError> {
    cmd.stdin(if input.is_some() { Stdio::piped() } else { Stdio::null() });
    let mut child = cmd
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| spawn_error(cmd, e))?;
    if let (Some(mut pipe), Some(text)) = (child.stdin.take(), input) {
        // A tool that exits without reading says why on stderr.
        let _ = pipe.write_all(text.as_bytes());
    }
    let out = child.wait_with_output().map_err(|e| spawn_error(cmd, e))?;
    if out.status.success() {
        return Ok(out.stdout);
    }
    let why = String::from_utf8_lossy(&out.stderr).trim().to_string();
    Err(K3sError::Tool { command: line(cmd), why: if why.is_empty() { out.status.to_string() } else { why } })
}

/// Runs a tool with its output on stderr.
pub fn show(cmd: &mut Command) -> Result<(), K3sError> {
    let status = cmd
        .stdin(Stdio::null())
        .stdout(io::stderr())
        .status()
        .map_err(|e| spawn_error(cmd, e))?;
    if status.success() { Ok(()) } else { Err(K3sError::Tool { command: line(cmd), why: status.to_string() }) }
}

/// `from | to`, failing if either does.
pub fn pipe(from: &mut Command, to: &mut Command) -> Result<(), K3sError> {
    let mut source = from
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .spawn()
        .map_err(|e| spawn_error(from, e))?;
    let Some(stream) = source.stdout.take() else {
        return Err(spawn_error(from, io::Error::other("no stdout")));
    };
    let sink = to.stdin(stream).stdout(io::stderr()).status().map_err(|e| spawn_error(to, e));
    // The pipe is closed by now, so this ends even if the sink never ran.
    to.stdin(Stdio::null());
    let read = source.wait().map_err(|e| spawn_error(from, e))?;
    let written = sink?;
    // The sink first: when it fails, the source fails too, on a broken pipe.
    // Either way the user has seen what both printed.
    for (cmd, status) in [(&*to, written), (&*from, read)] {
        if !status.success() {
            return Err(K3sError::Tool { command: line(cmd), why: status.to_string() });
        }
    }
    Ok(())
}

fn spawn_error(cmd: &Command, source: io::Error) -> K3sError {
    K3sError::Spawn { program: cmd.get_program().to_string_lossy().into_owned(), source }
}

/// The command as typed, for messages.
fn line(cmd: &Command) -> String {
    let words: Vec<_> = [cmd.get_program()].into_iter().chain(cmd.get_args()).map(|w| w.to_string_lossy()).collect();
    words.join(" ")
}
