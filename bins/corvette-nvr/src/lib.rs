//! Corvette NVR CLI entrypoint logic.

use std::fs;
use std::io::Write;
use std::path::Path;
use std::process::ExitCode;

use corvette_config::CorvetteConfig;
use corvette_reqcheck::verify_workspace;

/// Executes the Corvette NVR CLI with the provided arguments and output streams.
pub fn run<I, W1, W2>(args: I, out: &mut W1, err: &mut W2) -> ExitCode
where
    I: IntoIterator<Item = String>,
    W1: Write,
    W2: Write,
{
    let argv: Vec<String> = args.into_iter().collect();
    match argv.first().map(String::as_str) {
        Some("version") => cmd_version(out),
        Some("verify-requirements") => cmd_verify_requirements(&argv[1..], out, err),
        Some("validate-config") => cmd_validate_config(&argv[1..], out, err),
        _ => print_usage(err),
    }
}

fn cmd_version<W: Write>(out: &mut W) -> ExitCode {
    let _ = writeln!(out, "corvette-nvr {}", env!("CARGO_PKG_VERSION"));
    ExitCode::SUCCESS
}

fn cmd_verify_requirements<W1: Write, W2: Write>(
    args: &[String],
    out: &mut W1,
    err: &mut W2,
) -> ExitCode {
    let req_dir = args
        .first()
        .map(String::as_str)
        .unwrap_or("docs/requirements");
    let root = args.get(1).map(String::as_str).unwrap_or(".");
    match verify_workspace(Path::new(req_dir), Path::new(root)) {
        Ok(report) => {
            let _ = writeln!(
                out,
                "Requirements verified: {} epics, {} requirements ({} tagged in tests)",
                report.total_epics,
                report.total_requirements,
                report.verified_requirements.len()
            );
            ExitCode::SUCCESS
        }
        Err(e) => {
            let _ = writeln!(err, "Requirements verification failed: {e}");
            ExitCode::FAILURE
        }
    }
}

fn cmd_validate_config<W1: Write, W2: Write>(
    args: &[String],
    out: &mut W1,
    err: &mut W2,
) -> ExitCode {
    let Some(path) = args.first() else {
        let _ = writeln!(err, "Usage: corvette-nvr validate-config <path>");
        return ExitCode::FAILURE;
    };
    let yaml = match fs::read_to_string(path) {
        Ok(content) => content,
        Err(e) => {
            let _ = writeln!(err, "Failed to read '{path}': {e}");
            return ExitCode::FAILURE;
        }
    };
    match CorvetteConfig::from_yaml_str(&yaml) {
        Ok(cfg) => {
            let _ = writeln!(
                out,
                "Config valid: {} cameras, {} profiles",
                cfg.cameras.len(),
                cfg.profiles.len()
            );
            for (name, cam) in &cfg.cameras {
                let urls: Vec<&str> = cam.streams.iter().map(|s| s.url.redacted()).collect();
                let _ = writeln!(out, "  - {name}: {}", urls.join(", "));
            }
            ExitCode::SUCCESS
        }
        Err(e) => {
            let _ = writeln!(err, "Config validation failed: {e}");
            ExitCode::FAILURE
        }
    }
}

fn print_usage<W: Write>(err: &mut W) -> ExitCode {
    let _ = writeln!(
        err,
        "Usage: corvette-nvr <version|verify-requirements [req_dir] [root]|validate-config <path>>"
    );
    ExitCode::FAILURE
}

#[cfg(test)]
#[allow(clippy::expect_used)]
mod tests {
    use super::*;

    #[test]
    fn cli_version_and_usage_work() {
        let mut out = Vec::new();
        let mut err = Vec::new();
        let code = run(["version".to_owned()], &mut out, &mut err);
        assert_eq!(code, ExitCode::SUCCESS);
        assert!(String::from_utf8_lossy(&out).contains("corvette-nvr"));

        let mut out2 = Vec::new();
        let mut err2 = Vec::new();
        let code2 = run(Vec::<String>::new(), &mut out2, &mut err2);
        assert_eq!(code2, ExitCode::FAILURE);
        assert!(String::from_utf8_lossy(&err2).contains("Usage:"));
    }

    #[test]
    fn cli_verify_requirements_and_validate_config_work() {
        let manifest_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
        let root = manifest_dir
            .parent()
            .and_then(Path::parent)
            .expect("workspace root");
        let req_dir = root.join("docs").join("requirements");

        let mut out = Vec::new();
        let mut err = Vec::new();
        let code = run(
            [
                "verify-requirements".to_owned(),
                req_dir.display().to_string(),
                root.display().to_string(),
            ],
            &mut out,
            &mut err,
        );
        assert_eq!(code, ExitCode::SUCCESS);
        assert!(String::from_utf8_lossy(&out).contains("15 epics, 86 requirements"));

        let mut err_out = Vec::new();
        let mut err_buf = Vec::new();
        let bad_req = run(
            ["verify-requirements".to_owned(), "/nonexistent".to_owned()],
            &mut err_out,
            &mut err_buf,
        );
        assert_eq!(bad_req, ExitCode::FAILURE);

        let tmp_cfg = std::env::temp_dir().join(format!("corvette_cli_{}.yml", std::process::id()));
        fs::write(
            &tmp_cfg,
            "cameras:\n  front:\n    streams:\n      - url: rtsp://u:p@10.0.0.1/s\n        roles: [detect]\n",
        )
        .expect("write temp config");
        let mut cfg_out = Vec::new();
        let mut cfg_err = Vec::new();
        let cfg_code = run(
            ["validate-config".to_owned(), tmp_cfg.display().to_string()],
            &mut cfg_out,
            &mut cfg_err,
        );
        assert_eq!(cfg_code, ExitCode::SUCCESS);
        let stdout = String::from_utf8_lossy(&cfg_out);
        assert!(stdout.contains("rtsp://***@10.0.0.1/s"));
        assert!(!stdout.contains("u:p"));
        let _ = fs::remove_file(&tmp_cfg);

        let mut miss_out = Vec::new();
        let mut miss_err = Vec::new();
        assert_eq!(
            run(["validate-config".to_owned()], &mut miss_out, &mut miss_err),
            ExitCode::FAILURE
        );
    }
}
