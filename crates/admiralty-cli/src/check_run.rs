//! `admiralty check run --require-output <TEXT>... -- <ARGV...>`
//!
//! Executes a verification command directly via argv (never through a shell),
//! forwards its stdout/stderr, and fails if the child exits non-zero OR if any
//! `--require-output` substring is absent from combined output. This defeats
//! the 0-tests-matched `exit 0` false-pass trap in task verification.

use std::{
    error::Error,
    io::{self, Read, Write},
    process::{Command, Stdio},
    thread,
};

const MAX_MATCH_CAPTURE_BYTES: usize = 4 * 1024 * 1024;

#[derive(clap::Subcommand, Debug)]
pub enum CheckCommand {
    /// Run a check command via literal argv and assert required output substrings appear.
    Run {
        /// Substring(s) that must appear in the command's combined stdout/stderr.
        #[arg(long = "require-output")]
        require_output: Vec<String>,
        /// Command program and arguments after `--`.
        #[arg(last = true, required = true)]
        argv: Vec<String>,
    },
}

#[derive(Debug, PartialEq, Eq)]
pub struct CheckRunOutcome {
    pub exit_code: Option<i32>,
    pub missing_outputs: Vec<String>,
    pub truncated: bool,
}

impl CheckRunOutcome {
    pub fn passed(&self) -> bool {
        self.exit_code == Some(0) && self.missing_outputs.is_empty()
    }
}

pub fn execute_check(
    argv: &[String],
    require_output: &[String],
    forward_output: bool,
) -> Result<CheckRunOutcome, Box<dyn Error + Send + Sync>> {
    let Some((program, args)) = argv.split_first() else {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "check run requires a program after `--`",
        )
        .into());
    };
    if program.trim().is_empty()
        || program.contains('\0')
        || args.iter().any(|arg| arg.contains('\0'))
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "check run argv contains empty program or NUL byte",
        )
        .into());
    }
    let mut child = Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| io::Error::other("child stdout pipe unavailable"))?;
    let stderr = child
        .stderr
        .take()
        .ok_or_else(|| io::Error::other("child stderr pipe unavailable"))?;

    let drain = |mut reader: Box<dyn Read + Send>, to_stderr: bool| {
        thread::spawn(move || -> io::Result<(Vec<u8>, bool)> {
            let mut captured = Vec::new();
            let mut truncated = false;
            let mut buf = [0_u8; 8192];
            loop {
                let n = reader.read(&mut buf)?;
                if n == 0 {
                    break;
                }
                let slice = &buf[..n];
                if forward_output {
                    if to_stderr {
                        let _ = io::stderr().write_all(slice);
                    } else {
                        let _ = io::stdout().write_all(slice);
                    }
                }
                if captured.len() < MAX_MATCH_CAPTURE_BYTES {
                    let take = (MAX_MATCH_CAPTURE_BYTES - captured.len()).min(slice.len());
                    captured.extend_from_slice(&slice[..take]);
                    if take < slice.len() {
                        truncated = true;
                    }
                } else {
                    truncated = true;
                }
            }
            Ok((captured, truncated))
        })
    };

    let out_handle = drain(Box::new(stdout), false);
    let err_handle = drain(Box::new(stderr), true);
    let status = child.wait()?;
    let (out_bytes, out_trunc) = out_handle
        .join()
        .map_err(|_| io::Error::other("stdout capture thread panicked"))??;
    let (err_bytes, err_trunc) = err_handle
        .join()
        .map_err(|_| io::Error::other("stderr capture thread panicked"))??;

    let mut combined = String::from_utf8_lossy(&out_bytes).into_owned();
    if !err_bytes.is_empty() {
        combined.push('\n');
        combined.push_str(&String::from_utf8_lossy(&err_bytes));
    }

    let missing_outputs: Vec<String> = require_output
        .iter()
        .filter(|needle| !combined.contains(needle.as_str()))
        .cloned()
        .collect();

    Ok(CheckRunOutcome {
        exit_code: status.code(),
        missing_outputs,
        truncated: out_trunc || err_trunc,
    })
}

pub fn run(command: CheckCommand) -> Result<(), Box<dyn Error + Send + Sync>> {
    match command {
        CheckCommand::Run {
            require_output,
            argv,
        } => {
            let outcome = execute_check(&argv, &require_output, true)?;
            if outcome.passed() {
                return Ok(());
            }
            if outcome.exit_code != Some(0) {
                return Err(io::Error::other(format!(
                    "check command exited with {:?}",
                    outcome.exit_code
                ))
                .into());
            }
            Err(io::Error::other(format!(
                "check command exited 0 but missed required output: {}",
                outcome.missing_outputs.join(", ")
            ))
            .into())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn check_run_passes_when_exit_zero_and_all_required_outputs_match() {
        let argv = vec![
            "/bin/sh".into(),
            "-c".into(),
            "printf 'test alpha ... ok\\n'; printf 'stderr note\\n' >&2".into(),
        ];
        let outcome = execute_check(
            &argv,
            &["test alpha ... ok".into(), "stderr note".into()],
            false,
        )
        .expect("check executes");
        assert!(outcome.passed());
        assert!(outcome.missing_outputs.is_empty());
    }

    #[test]
    fn check_run_fails_on_zero_tests_matched_exit_zero_trap() {
        let argv = vec![
            "/bin/sh".into(),
            "-c".into(),
            "printf 'running 0 tests\\ntest result: ok. 0 passed\\n'".into(),
        ];
        let outcome = execute_check(&argv, &["test expected_case ... ok".into()], false)
            .expect("check executes");
        assert_eq!(outcome.exit_code, Some(0));
        assert!(!outcome.passed());
        assert_eq!(outcome.missing_outputs, vec!["test expected_case ... ok"]);
    }

    #[test]
    fn check_run_fails_on_nonzero_exit_even_if_output_matches() {
        let argv = vec![
            "/bin/sh".into(),
            "-c".into(),
            "printf 'test alpha ... ok\\n'; exit 1".into(),
        ];
        let outcome =
            execute_check(&argv, &["test alpha ... ok".into()], false).expect("check executes");
        assert_eq!(outcome.exit_code, Some(1));
        assert!(!outcome.passed());
    }
}
