//! Exhaustive closed error taxonomy (`E-01`–`E-12`), protocol constants,
//! and `INV-08` (Zero Network Activity) static workspace verification.

use std::fs;
use std::path::Path;

use pinyin_protocol::{
    ImeError, BIGRAM_WINDOW_SECS, CONFIG_SCHEMA_VERSION, IPC_TIMEOUT_MS, MAX_IMPORT_FILE_BYTES,
    MAX_IMPORT_MALFORMED_LINES, MAX_IPC_FRAME_BYTES, PROTOCOL_VERSION, SHIFT_TAP_MAX_MS,
};

/// `E-01`–`E-12`: Verifies every closed `ImeError` variant returns its exact stable
/// `error_id()` (`"E-01"` ..= `"E-12"`) and includes that ID in its `Display` string.
#[test]
fn e01_through_e12_closed_error_taxonomy_ids_and_display() {
    let all_errors: [(ImeError, &str); 12] = [
        (ImeError::InvalidInput("x".into()), "E-01"),
        (ImeError::InvalidConfig("x".into()), "E-02"),
        (ImeError::InvalidImportFormat("x".into()), "E-03"),
        (ImeError::LexiconCorrupted("x".into()), "E-04"),
        (ImeError::StorageIoFailure("x".into()), "E-05"),
        (ImeError::StorageSchemaMismatch("x".into()), "E-06"),
        (ImeError::IpcUnavailable("x".into()), "E-07"),
        (ImeError::IpcTimeout("x".into()), "E-08"),
        (ImeError::IpcProtocolViolation("x".into()), "E-09"),
        (ImeError::IpcVersionMismatch("x".into()), "E-10"),
        (ImeError::ElevationRequired("x".into()), "E-11"),
        (ImeError::RegistrationFailure("x".into()), "E-12"),
    ];

    for (err, expected_id) in all_errors {
        assert_eq!(err.error_id(), expected_id);
        let msg = err.to_string();
        assert!(
            msg.contains(expected_id),
            "Display output {msg:?} must contain {expected_id}"
        );
    }
}

/// Verifies all shared contract constants in `pinyin_protocol` match `design.md` Section A.2.
#[test]
fn protocol_constants_match_design_contract() {
    assert_eq!(PROTOCOL_VERSION, 1);
    assert_eq!(CONFIG_SCHEMA_VERSION, 1);
    assert_eq!(MAX_IPC_FRAME_BYTES, 65_536);
    assert_eq!(IPC_TIMEOUT_MS, 50);
    assert_eq!(SHIFT_TAP_MAX_MS, 500);
    assert_eq!(BIGRAM_WINDOW_SECS, 30);
    assert_eq!(MAX_IMPORT_FILE_BYTES, 50 * 1024 * 1024);
    assert_eq!(MAX_IMPORT_MALFORMED_LINES, 10_000);
}

fn collect_files_recursive(dir: &Path, ext: &str, out: &mut Vec<std::path::PathBuf>) {
    if !dir.exists() {
        return;
    }
    let entries = fs::read_dir(dir).expect("read directory");
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            collect_files_recursive(&path, ext, out);
        } else if path.extension().and_then(|e| e.to_str()) == Some(ext) {
            out.push(path);
        }
    }
}

/// `INV-08` (Zero Network Activity): Verifies zero banned network crates in workspace manifests
/// and zero TCP/UDP/WinHTTP/WinInet socket APIs in production crate source files.
#[test]
fn inv08_zero_network_crates_and_zero_socket_usage_in_workspace() {
    let workspace_root = Path::new(env!("CARGO_MANIFEST_DIR"));

    // 1. Check root Cargo.toml and crates/*/Cargo.toml for banned network crates.
    let banned_crates = [
        "reqwest",
        "hyper",
        "ureq",
        "tokio",
        "surf",
        "isahc",
        "attohttpc",
    ];
    let mut manifests = vec![workspace_root.join("Cargo.toml")];
    let crates_dir = workspace_root.join("crates");
    if crates_dir.exists() {
        for entry in fs::read_dir(&crates_dir)
            .expect("read crates dir")
            .flatten()
        {
            let m = entry.path().join("Cargo.toml");
            if m.exists() {
                manifests.push(m);
            }
        }
    }

    for manifest in &manifests {
        let text = fs::read_to_string(manifest).expect("read Cargo.toml");
        let parsed: toml::Value = toml::from_str(&text).expect("parse Cargo.toml");
        for section in [
            "dependencies",
            "dev-dependencies",
            "build-dependencies",
        ] {
            if let Some(table) = parsed.get(section).and_then(|v| v.as_table()) {
                for banned in banned_crates {
                    assert!(
                        !table.contains_key(banned),
                        "INV-08 violation: banned network crate `{banned}` found in {} [{section}]",
                        manifest.display()
                    );
                }
            }
        }
        if let Some(ws_deps) = parsed
            .get("workspace")
            .and_then(|w| w.get("dependencies"))
            .and_then(|d| d.as_table())
        {
            for banned in banned_crates {
                assert!(
                    !ws_deps.contains_key(banned),
                    "INV-08 violation: banned network crate `{banned}` found in workspace.dependencies"
                );
            }
        }
    }

    // 2. Scan production Rust sources under crates/*/src/ for socket / HTTP APIs.
    let banned_tokens = [
        "std::net::TcpStream",
        "std::net::TcpListener",
        "std::net::UdpSocket",
        "use std::net",
        "WinHttpOpen",
        "WinHttpConnect",
        "InternetOpenW",
        "InternetOpenA",
        "Win32_Networking_WinHttp",
        "Win32_Networking_WinInet",
    ];
    let mut rs_files = Vec::new();
    if crates_dir.exists() {
        for entry in fs::read_dir(&crates_dir)
            .expect("read crates dir")
            .flatten()
        {
            collect_files_recursive(&entry.path().join("src"), "rs", &mut rs_files);
        }
    }

    for rs in &rs_files {
        let src = fs::read_to_string(rs).expect("read rust source file");
        for (line_idx, raw_line) in src.lines().enumerate() {
            let code_only = raw_line.split("//").next().unwrap_or("");
            for token in banned_tokens {
                assert!(
                    !code_only.contains(token),
                    "INV-08 violation: forbidden network token `{token}` at {}:{}",
                    rs.display(),
                    line_idx + 1
                );
            }
        }
    }
}
