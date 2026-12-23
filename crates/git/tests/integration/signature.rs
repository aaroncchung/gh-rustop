use std::process::Command;

use crate::common::Fixture;
use gh_rustop_git::history::{SignatureStatus, check_signature, commit_info};

#[tokio::test]
async fn ssh_signed_commits_are_found_and_checked() {
    let f = Fixture::new().await;
    f.write("a.txt", "a\n");
    let plain = f.commit_all("plain").await;
    let keys = tempfile::tempdir().unwrap();
    let key = keys.path().join("id");
    let made = Command::new("ssh-keygen").args(["-q", "-t", "ed25519", "-N", "", "-C", "", "-f"]).arg(&key).status();
    if !made.is_ok_and(|s| s.success()) {
        eprintln!("skipped: no ssh-keygen");
        return;
    }
    let key = key.to_string_lossy().replace('\\', "/");
    f.git(&["config", "gpg.format", "ssh"]).await;
    f.git(&["config", "user.signingkey", &format!("{key}.pub")]).await;
    // The word in a message isn't a signature.
    f.git(&["commit", "-q", "--allow-empty", "-m", "gpgsig\n\ngpgsig x"]).await;
    let mention = f.head().await;
    f.git(&["commit", "-q", "--allow-empty", "-S", "-m", "signed"]).await;
    let signed = f.head().await;
    for (id, expected) in [(&plain, false), (&mention, false), (&signed, true)] {
        assert_eq!(commit_info(&f.paths, id.trim()).unwrap().signed, expected);
    }

    // No allowed signers file: Git can't tell whose key it is.
    let c = check_signature(&f.runner, f.wd(), signed.trim()).await.unwrap();
    assert_eq!(c.status, SignatureStatus::Unchecked);
    let signers = keys.path().join("signers");
    std::fs::write(&signers, "").unwrap();
    f.git(&["config", "gpg.ssh.allowedSignersFile", &signers.to_string_lossy().replace('\\', "/")]).await;
    let c = check_signature(&f.runner, f.wd(), signed.trim()).await.unwrap();
    assert_eq!(c.status, SignatureStatus::Untrusted);
    let public = std::fs::read_to_string(format!("{key}.pub")).unwrap();
    std::fs::write(&signers, format!("test@example.com {public}")).unwrap();
    let c = check_signature(&f.runner, f.wd(), signed.trim()).await.unwrap();
    assert_eq!((c.status, c.signer.as_str()), (SignatureStatus::Good, "test@example.com"));
    assert!(c.key.starts_with("SHA256:"), "{}", c.key);
}
