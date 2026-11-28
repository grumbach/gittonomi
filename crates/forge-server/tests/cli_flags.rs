//! The server binary refuses options it does not read, before touching any
//! state: a removed or misspelt option is never ignored silently.

use std::process::{Command, Output};

const BIN: &str = env!("CARGO_BIN_EXE_forge-server");

fn run(args: &[&str]) -> std::io::Result<Output> {
    Command::new(BIN).args(args).output()
}

#[test]
fn the_archiver_refuses_an_unknown_option() -> std::io::Result<()> {
    let out = run(&["archiver", "--state-dir", "x", "--hook-urll", "y"])?;
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(1), "{stderr}");
    assert!(stderr.contains("unknown option --hook-urll"), "{stderr}");
    Ok(())
}

/// A lost `archive.db` beside recovery cards of this instance: the archiver
/// refuses to start (it would publish new archives over their recovery
/// Pointers), before touching anything; cards of another instance (the
/// documented recovery gives the instance a new id) do not stop it there.
#[test]
fn the_archiver_refuses_a_lost_database_beside_its_own_cards() -> std::io::Result<()> {
    let state = forge_archive::scratch::fresh_dir("cli-lost-db").join("state");
    std::fs::create_dir_all(state.join("recovery"))?;
    let card = |instance: &str| {
        format!(
            r#"{{"archive_id":"{a}","pointer_address":"{a}","archive_public_key":"00","key_id":"00","forge_instance":"{instance}","forge_repo_id":1,"full_name":"alice/demo","sealed":true}}"#,
            a = "11".repeat(32)
        )
    };
    std::fs::write(state.join("recovery").join("a.json"), card("gitea-old"))?;
    let state_s = state.display().to_string();
    let args = |instance: &'static str| {
        vec![
            "archiver".to_string(),
            "--state-dir".to_string(),
            state_s.clone(),
            "--forge-instance".to_string(),
            instance.to_string(),
            "--port".to_string(),
            "1".to_string(),
            // No devnet here: nothing past the check connects anywhere.
            "--devnet-state-dir".to_string(),
            format!("{state_s}/no-devnet"),
        ]
    };
    let own = Command::new(BIN).args(args("gitea-old")).output()?;
    let stderr = String::from_utf8_lossy(&own.stderr);
    assert_eq!(own.status.code(), Some(1), "{stderr}");
    assert!(
        stderr.contains("recovery card of this instance"),
        "{stderr}"
    );
    assert!(!state.join("archive.db").exists(), "nothing written");
    // Another instance's card: past this check (it fails later, on what this
    // test does not give it, never on the card).
    let other = Command::new(BIN).args(args("gitea-new")).output()?;
    let stderr = String::from_utf8_lossy(&other.stderr);
    assert!(
        !stderr.contains("recovery card of this instance"),
        "{stderr}"
    );
    Ok(())
}

/// A lost `archive-key.hex` beside an existing `archive.db`: the archiver
/// refuses to start (a new key would verify none of its archives, and every
/// recovery card would be rewritten with it), before creating anything.
#[test]
fn the_archiver_refuses_a_lost_signing_key_beside_its_database() -> std::io::Result<()> {
    let state = forge_archive::scratch::fresh_dir("cli-lost-key").join("state");
    std::fs::create_dir_all(&state)?;
    std::fs::write(state.join("archive.db"), b"")?;
    let state_s = state.display().to_string();
    let out = Command::new(BIN)
        .args([
            "archiver",
            "--state-dir",
            &state_s,
            "--forge-instance",
            "gitea-x",
            "--port",
            "1",
            "--devnet-state-dir",
            &format!("{state_s}/no-devnet"),
        ])
        .output()?;
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(1), "{stderr}");
    assert!(stderr.contains("archive-key.hex is missing"), "{stderr}");
    assert!(!state.join("archive-key.hex").exists(), "no new key made");
    Ok(())
}

/// Anvil's public test account 0 (a well-known, local-only key).
const TEST_KEY: &str = "ac0974bec39a17e36ba4a6b4d238ff944bacb478cbed5efcae784d7bf4f2ff80";

/// A mainnet command line that is wrong in any way stops before anything is
/// written (the state directory is not even created) or connected, and the
/// wallet key is never echoed.
#[test]
fn the_archiver_refuses_a_wrong_mainnet_command_line_before_writing() -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let dir = forge_archive::scratch::fresh_dir("cli-mainnet");
    let state = dir.join("state");
    let key = dir.join("wallet.key");
    std::fs::write(&key, TEST_KEY)?;
    std::fs::set_permissions(&key, std::fs::Permissions::from_mode(0o600))?;
    let open_key = dir.join("open.key");
    std::fs::write(&open_key, TEST_KEY)?;
    std::fs::set_permissions(&open_key, std::fs::Permissions::from_mode(0o644))?;
    let (s, k, ok) = (
        state.display().to_string(),
        key.display().to_string(),
        open_key.display().to_string(),
    );
    let floors = ["--spend-min-tokens-atto", "1", "--spend-min-gas-wei", "1"];
    let cases: Vec<(Vec<&str>, &str)> = vec![
        (
            vec!["--mainnet", "--wallet-key-file", &k],
            "--mainnet needs --spend-min-tokens-atto and --spend-min-gas-wei",
        ),
        (
            [
                &[
                    "--mainnet",
                    "--wallet-key-file",
                    &k,
                    "--devnet-state-dir",
                    "x",
                ][..],
                &floors,
            ]
            .concat(),
            "--mainnet and --devnet-state-dir exclude each other",
        ),
        (
            [
                &["--mainnet", "--wallet-key-file", &k, "--test-hooks"][..],
                &floors,
            ]
            .concat(),
            "--mainnet and --test-hooks exclude each other",
        ),
        (
            [&["--mainnet"][..], &floors].concat(),
            "--wallet-key-file is required",
        ),
        (
            [&["--mainnet", "--wallet-key-file", &ok][..], &floors].concat(),
            "chmod 600",
        ),
        (
            vec!["--wallet-key-file", &k],
            "--wallet-key-file is for --mainnet only",
        ),
        (
            vec![
                "--mainnet",
                "--wallet-key-file",
                &k,
                "--spend-min-tokens-atto",
                "1",
            ],
            "--spend-min-tokens-atto and --spend-min-gas-wei go together",
        ),
        (
            [
                &[
                    "--mainnet",
                    "--wallet-key-file",
                    &k,
                    "--spend-min-tokens-atto",
                    "lots",
                ][..],
                &floors[2..],
            ]
            .concat(),
            "--spend-min-tokens-atto must be a whole number of atto",
        ),
    ];
    for (extra, expected) in cases {
        let mut args = vec![
            "archiver",
            "--state-dir",
            &s,
            "--forge-instance",
            "gitea-x",
            "--port",
            "1",
        ];
        args.extend(extra.iter().copied());
        let out = run(&args)?;
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert_eq!(out.status.code(), Some(1), "{args:?}: {stderr}");
        assert!(stderr.contains(expected), "{args:?}: {stderr}");
        assert!(!stderr.contains(TEST_KEY), "the key was echoed: {stderr}");
        assert!(!state.exists(), "{args:?} created {}", state.display());
    }
    Ok(())
}

/// The free tools refuse a key file others can read, and both networks at
/// once, without connecting anywhere or echoing the key.
#[test]
fn forge_cli_refuses_an_open_key_file_and_two_networks() -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let cli = env!("CARGO_BIN_EXE_forge-cli");
    let dir = forge_archive::scratch::fresh_dir("cli-mainnet-tools");
    let open_key = dir.join("open.key");
    std::fs::write(&open_key, TEST_KEY)?;
    std::fs::set_permissions(&open_key, std::fs::Permissions::from_mode(0o644))?;
    let ok = open_key.display().to_string();
    for (args, expected) in [
        (
            vec!["wallet", "--mainnet", "--wallet-key-file", &ok],
            "chmod 600",
        ),
        (
            vec![
                "quote",
                "--file",
                &ok,
                "--mainnet",
                "--devnet-state-dir",
                "x",
            ],
            "--mainnet and --devnet-state-dir exclude each other",
        ),
        (
            vec![
                "recover",
                "--card",
                "/nonexistent-card.json",
                "--dest",
                "d",
                "--mainnet",
            ],
            "No such file or directory",
        ),
        (
            vec!["wallet", "--wallet-key-file", &ok],
            "--wallet-key-file is for --mainnet only",
        ),
    ] {
        let out = Command::new(cli).args(&args).output()?;
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert_eq!(out.status.code(), Some(1), "{args:?}: {stderr}");
        assert!(stderr.contains(expected), "{args:?}: {stderr}");
        assert!(!stderr.contains(TEST_KEY), "the key was echoed: {stderr}");
    }
    Ok(())
}

/// A mainnet archiver pays only from the wallet the operator approved: a key
/// file that holds another one is refused before anything is written, and an
/// argument that looks like a key is never echoed.
#[test]
fn the_archiver_refuses_a_key_of_another_wallet_and_never_echoes_a_key() -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let dir = forge_archive::scratch::fresh_dir("cli-mainnet-address");
    let state = dir.join("state");
    let key = dir.join("wallet.key");
    std::fs::write(&key, TEST_KEY)?;
    std::fs::set_permissions(&key, std::fs::Permissions::from_mode(0o600))?;
    let (s, k) = (state.display().to_string(), key.display().to_string());
    let other = "0x70997970C51812dc3A010C7d01b50e0d17dc79C8";
    let out = run(&[
        "archiver",
        "--state-dir",
        &s,
        "--forge-instance",
        "gitea-x",
        "--port",
        "1",
        "--mainnet",
        "--wallet-key-file",
        &k,
        "--wallet-address",
        other,
        "--spend-min-tokens-atto",
        "0",
        "--spend-min-gas-wei",
        "0",
    ])?;
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(1), "{stderr}");
    assert!(stderr.contains("not the approved wallet"), "{stderr}");
    assert!(!stderr.contains(TEST_KEY), "the key was echoed: {stderr}");
    assert!(!state.exists(), "the refusal created {}", state.display());
    // A private key given as the address: refused, never echoed.
    let out = run(&[
        "archiver",
        "--state-dir",
        &s,
        "--forge-instance",
        "gitea-x",
        "--port",
        "1",
        "--mainnet",
        "--wallet-key-file",
        &k,
        "--wallet-address",
        &format!("0x{TEST_KEY}"),
        "--spend-min-tokens-atto",
        "0",
        "--spend-min-gas-wei",
        "0",
    ])?;
    let stderr = String::from_utf8_lossy(&out.stderr).to_ascii_lowercase();
    assert_eq!(out.status.code(), Some(1), "{stderr}");
    assert!(stderr.contains("not printed"), "{stderr}");
    assert!(!stderr.contains(TEST_KEY), "the key was echoed: {stderr}");
    // No approved wallet named: refused too.
    let out = run(&[
        "archiver",
        "--state-dir",
        &s,
        "--forge-instance",
        "gitea-x",
        "--port",
        "1",
        "--mainnet",
        "--wallet-key-file",
        &k,
        "--spend-min-tokens-atto",
        "0",
        "--spend-min-gas-wei",
        "0",
    ])?;
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(1), "{stderr}");
    assert!(
        stderr.contains("--mainnet needs --wallet-address"),
        "{stderr}"
    );
    assert!(!state.exists(), "the refusal created {}", state.display());
    for args in [
        vec!["archiver", TEST_KEY],
        vec!["archiver", "--state-dir"],
        vec!["archiver", &format!("--wallet-key-file={TEST_KEY}")],
    ] {
        let out = run(&args)?;
        let stderr = String::from_utf8_lossy(&out.stderr).to_ascii_lowercase();
        assert_eq!(out.status.code(), Some(1), "{args:?}: {stderr}");
        assert!(
            !stderr.contains(TEST_KEY),
            "{args:?}: the key was echoed: {stderr}"
        );
    }
    let cli = env!("CARGO_BIN_EXE_forge-cli");
    let out = Command::new(cli)
        .args(["wallet", "--mainnet", "--wallet-key-file", TEST_KEY])
        .output()?;
    let stderr = String::from_utf8_lossy(&out.stderr).to_ascii_lowercase();
    assert_eq!(out.status.code(), Some(1), "{stderr}");
    assert!(stderr.contains("not printed"), "{stderr}");
    assert!(!stderr.contains(TEST_KEY), "the key was echoed: {stderr}");
    Ok(())
}
