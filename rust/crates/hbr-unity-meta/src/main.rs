use std::env;
use std::io::{self, BufRead, BufWriter, Write};
use std::path::PathBuf;
use std::process::ExitCode;

use serde::{Deserialize, Serialize};

use hbr_unity_meta::catalog::parse_catalog_summary_file;
use hbr_unity_meta::error::MetaError;
use hbr_unity_meta::{scan_bundle, BundleScanOutput};

#[derive(Deserialize)]
struct ScanRequest {
    path: String,
}

#[derive(Serialize)]
struct ScanResponse {
    status: &'static str,
    path: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    result: Option<BundleScanOutput>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error_code: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    message: Option<String>,
}

fn response_for_path(path: &str) -> ScanResponse {
    match scan_bundle(&PathBuf::from(path)) {
        Ok(out) => ScanResponse {
            status: "ok",
            path: path.to_string(),
            result: Some(out),
            error_code: None,
            message: None,
        },
        Err(err) => {
            let status = match &err {
                MetaError::Unsupported { .. } => "unsupported",
                _ => "error",
            };
            ScanResponse {
                status,
                path: path.to_string(),
                result: None,
                error_code: Some(err.code().to_string()),
                message: Some(err.to_string()),
            }
        }
    }
}

fn main() -> ExitCode {
    let args: Vec<String> = env::args().skip(1).collect();
    if args.is_empty() || args[0] == "--help" || args[0] == "-h" {
        eprintln!(
            "usage:\n  hbr-unity-meta scan-bundle <path>...\n  hbr-unity-meta scan-stdin\n  hbr-unity-meta catalog-summary <catalog.bin>"
        );
        return ExitCode::SUCCESS;
    }

    match args[0].as_str() {
        "scan-bundle" => {
            if args.len() < 2 {
                eprintln!("scan-bundle requires at least one bundle path");
                return ExitCode::from(2);
            }
            let stdout = io::stdout();
            let mut out = BufWriter::new(stdout.lock());
            for p in &args[1..] {
                let resp = response_for_path(p);
                if serde_json::to_writer(&mut out, &resp).is_err() || writeln!(&mut out).is_err() {
                    return ExitCode::from(1);
                }
            }
            let _ = out.flush();
            ExitCode::SUCCESS
        }
        "scan-stdin" => {
            let stdin = io::stdin();
            let stdout = io::stdout();
            let mut out = BufWriter::new(stdout.lock());
            for line in stdin.lock().lines() {
                let Ok(raw) = line else { break };
                let trimmed = raw.trim();
                if trimmed.is_empty() {
                    continue;
                }
                let path = if trimmed.starts_with('{') {
                    match serde_json::from_str::<ScanRequest>(trimmed) {
                        Ok(req) => req.path,
                        Err(e) => {
                            let resp = ScanResponse {
                                status: "error",
                                path: String::new(),
                                result: None,
                                error_code: Some("bad_request".to_string()),
                                message: Some(e.to_string()),
                            };
                            let _ = serde_json::to_writer(&mut out, &resp);
                            let _ = writeln!(&mut out);
                            let _ = out.flush();
                            continue;
                        }
                    }
                } else {
                    trimmed.to_string()
                };
                let resp = response_for_path(&path);
                if serde_json::to_writer(&mut out, &resp).is_err()
                    || writeln!(&mut out).is_err()
                    || out.flush().is_err()
                {
                    return ExitCode::from(1);
                }
            }
            ExitCode::SUCCESS
        }
        "catalog-summary" => {
            if args.len() != 2 {
                eprintln!("catalog-summary requires <catalog.bin>");
                return ExitCode::from(2);
            }
            match parse_catalog_summary_file(&PathBuf::from(&args[1])) {
                Ok((summary, _bundles)) => {
                    if let Err(e) = serde_json::to_writer_pretty(io::stdout(), &summary) {
                        eprintln!("write error: {e}");
                        return ExitCode::from(1);
                    }
                    println!();
                    ExitCode::SUCCESS
                }
                Err(e) => {
                    eprintln!("catalog-summary error: {e}");
                    ExitCode::from(1)
                }
            }
        }
        other => {
            eprintln!("unknown subcommand: {other}");
            ExitCode::from(2)
        }
    }
}
