//! graff's own provider sign-ins end to end, against a fake `graff`: the link
//! and code reach the caller, graff's exit 0 on a refusal is not a success, a
//! finished sign-in shows as signed in, and cancelling leaves an existing login
//! alone.
//!
//! One test function: resolving `graff` reads process env, and this sets it.
#![cfg(unix)]

use std::path::{Path, PathBuf};
use std::time::Duration;

use harness_engine::{AgentAccounts, AgentAccountsConfig};
use harness_proto::{AgentLoginMode, AgentLoginStatus};

fn test_accounts(root: &Path) -> (AgentAccounts, PathBuf) {
    let home = root.join("graff-home");
    std::fs::create_dir_all(&home).expect("graff home");
    let config = AgentAccountsConfig {
        data_dir: root.join("data"),
        claude_config_dir: root.join("claude"),
        claude_config_file: root.join("claude.json"),
        codex_home: root.join("codex"),
        cursor_sdk_auth_file: root.join("cursor-sdk").join("auth.json"),
        graff_home: home.clone(),
    };
    (AgentAccounts::new(config), home)
}

/// A `graff` that behaves like the real `graff login`, per provider:
/// - xai:  prints link + code, writes its credential, prints `✓`
/// - kimi: prints link + code, then `✗ …` and exits 0 (the real quirk)
/// - zai:  prints a link (no code) and parks until killed
fn fake_graff(dir: &Path) -> PathBuf {
    use std::os::unix::fs::PermissionsExt;
    let path = dir.join("fake-graff");
    std::fs::write(
        &path,
        r#"#!/bin/sh
[ "$1" = "--version" ] && { echo "graff 0.0.302.6"; exit 0; }
RECORD="$HOME/.graff/credentials/chatgpt-new.json"
if [ "$1" = logout ]; then
  [ "$2" = chatgpt-new ] || exit 64
  # Like graff: revoke, clear the tokens, keep the registration and account.
  printf '{"email":"fixture@example.com","client_id":"oaiapp_fixture","access_token":"","refresh_token":"","scopes":[]}' > "$RECORD"
  printf '✓ signed out of ChatGPT on this computer\n'
  exit 0
fi
[ "$1" = login ] || exit 64
case "$2" in
xai)
  printf '\nTo log in to Grok (xAI), open this URL (browser should open automatically):\n\n  https://accounts.x.ai/device?user_code=ABCD-1234\n\nand confirm the code:  ABCD-1234\n\nwaiting for authorization…\n'
  command -v open > "$HOME/open-resolved"
  sleep 1
  mkdir -p "$HOME/.xai/credentials"
  printf '{"access_token":"a"}' > "$HOME/.xai/credentials/graff-oauth.json"
  printf '✓ logged into Grok (xAI)\n'
  ;;
kimi)
  printf '\nTo log in to Kimi, open this URL (browser should open automatically):\n\n  https://www.kimi.com/authorize?c=Q\n\nand confirm the code:  Q\n\nwaiting for authorization…\n'
  sleep 1
  printf '✗ the code expired — run `graff login kimi` again\n'
  ;;
zai)
  printf '\nTo log in to Z.AI Coding Plan, open this URL (browser should open automatically):\n\n  https://chat.z.ai/cli/authorize?flow=f1\n\nwaiting for authorization…\n'
  exec sleep 30
  ;;
claude-agent)
  # Like graff: ask Claude Code, then record the choice or refuse with `✗`.
  if [ -f "$HOME/no-claude-login" ]; then
    printf '✗ Claude Code is not signed in. Run `claude auth login` in a terminal, then sign in to Claude Agent again.\n'
    exit 1
  fi
  mkdir -p "$HOME/.graff/credentials"
  printf '{"claude":"claude"}\n' > "$HOME/.graff/credentials/claude-agent.json"
  printf '✓ Claude Agent is ready: graff runs your Claude Code login.\n'
  ;;
chatgpt-new)
  printf 'waiting for the sign-in on the execution device …\n'
  sleep 1
  mkdir -p "$HOME/.graff/credentials"
  if [ -f "$HOME/deny-plan" ]; then
    printf '{"email":"fixture@example.com","client_id":"oaiapp_fixture","access_token":"fixture","scopes":["email","openid"]}' > "$RECORD"
    printf '✓ signed in to ChatGPT as fixture, but plan usage was not allowed.\n'
  else
    printf '{"email":"fixture@example.com","client_id":"oaiapp_fixture","access_token":"fixture","scopes":["chatgpt.tokens.use.direct","email","openid"]}' > "$RECORD"
    printf '✓ signed in to ChatGPT as fixture; plan usage is on. Use it with /model chatgpt-new or `graff --model chatgpt-new/gpt-6.1-sol`. Manage usage: https://chatgpt.com/settings/usage\n'
  fi
  ;;
esac
"#,
    )
    .expect("fake graff");
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).expect("chmod");
    path
}

/// Poll until the flow leaves Pending (or give up).
async fn settle(accounts: &AgentAccounts, login_id: &str) -> harness_proto::AgentLoginPoll {
    for _ in 0..100 {
        let poll = accounts.poll_login(login_id).await.expect("poll");
        if poll.status != AgentLoginStatus::Pending {
            return poll;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    panic!("sign-in never settled");
}

fn signed_in(accounts: &AgentAccounts) -> Vec<(String, bool)> {
    accounts
        .list_graff_logins()
        .into_iter()
        .map(|row| (row.id, row.signed_in))
        .collect()
}

#[tokio::test]
async fn graff_provider_sign_ins_end_to_end() {
    let root = tempfile::tempdir().unwrap();
    let fake = fake_graff(root.path());
    // SAFETY: the only test in this binary, so nothing else reads env meanwhile.
    unsafe {
        std::env::set_var("GRAFF_EXECUTABLE", &fake);
        // The provider catalog also reads Anthropic's configurable home.
        // Never let this fixture inspect a real account from the caller's env.
        std::env::set_var("ANTHROPIC_CONFIG_DIR", root.path().join("anthropic"));
    };
    let (accounts, home) = test_accounts(root.path());

    // Nothing signed in yet, in provider order.
    assert_eq!(
        signed_in(&accounts),
        [
            ("xai".into(), false),
            ("kimi".into(), false),
            ("zai".into(), false),
            ("chatgpt-new".into(), false),
            ("anthropic".into(), false),
            ("claude-agent".into(), false)
        ]
    );
    let names: Vec<_> = accounts
        .list_graff_logins()
        .into_iter()
        .map(|r| r.name)
        .collect();
    assert_eq!(
        names,
        [
            "xAI",
            "Kimi",
            "Z.AI",
            "ChatGPT",
            "Anthropic Console",
            "Claude Agent"
        ]
    );

    // xAI: the link and code come back, graff's own opener is muted, and the
    // sign-in finishes once graff has written the credential.
    let start = accounts.start_graff_login("xai").await.expect("start xai");
    assert_eq!(
        start.url,
        "https://accounts.x.ai/device?user_code=ABCD-1234"
    );
    assert_eq!(start.code.as_deref(), Some("ABCD-1234"));
    assert_eq!(start.mode, AgentLoginMode::Browser);
    let poll = settle(&accounts, &start.login_id).await;
    assert_eq!(poll.status, AgentLoginStatus::Done, "{:?}", poll.message);
    assert_eq!(
        signed_in(&accounts),
        [
            ("xai".into(), true),
            ("kimi".into(), false),
            ("zai".into(), false),
            ("chatgpt-new".into(), false),
            ("anthropic".into(), false),
            ("claude-agent".into(), false)
        ]
    );
    let opener =
        std::fs::read_to_string(home.join("open-resolved")).expect("graff ran `command -v open`");
    assert!(
        opener.contains(".noop-open"),
        "graff's `open` must resolve to the muted stand-in, got {opener:?}"
    );
    // A settled flow is gone.
    assert!(accounts.poll_login(&start.login_id).await.is_err());

    // Kimi: graff exits 0 after `✗ …`. That is a failure, in graff's words,
    // and nothing is signed in.
    let start = accounts
        .start_graff_login("kimi")
        .await
        .expect("start kimi");
    assert_eq!(start.code.as_deref(), Some("Q"));
    let poll = settle(&accounts, &start.login_id).await;
    assert_eq!(poll.status, AgentLoginStatus::Error);
    assert_eq!(
        poll.message.as_deref(),
        Some("the code expired — run `graff login kimi` again")
    );
    assert!(!signed_in(&accounts)[1].1);

    // ChatGPT's real success line includes model and usage guidance after the
    // plan-granted clause. It must still complete host-browser recovery.
    let start = accounts
        .start_graff_login("chatgpt-new")
        .await
        .expect("start ChatGPT");
    assert_eq!(start.mode, AgentLoginMode::HostBrowser);
    assert!(start.url.is_empty());
    assert_eq!(start.code, None);
    let poll = settle(&accounts, &start.login_id).await;
    assert_eq!(poll.status, AgentLoginStatus::Done, "{:?}", poll.message);
    // The first sign-in registers graff in the account: the one-time
    // confirmation rides the Done poll.
    assert_eq!(
        poll.message.as_deref(),
        Some(harness_proto::CHATGPT_PLAN_CONFIRMATION)
    );
    let chatgpt = accounts
        .list_graff_logins()
        .into_iter()
        .find(|row| row.id == "chatgpt-new")
        .unwrap();
    assert!(chatgpt.signed_in);
    assert_eq!(chatgpt.plan_usage, Some(true));
    assert_eq!(chatgpt.account.as_deref(), Some("fixture@example.com"));

    // A returning sign-in finishes without the confirmation.
    let start = accounts
        .start_graff_login("chatgpt-new")
        .await
        .expect("restart ChatGPT");
    let poll = settle(&accounts, &start.login_id).await;
    assert_eq!(poll.status, AgentLoginStatus::Done, "{:?}", poll.message);
    assert_eq!(poll.message, None);

    // A credential rewrite and zero exit without plan access remain failures,
    // and the listing says plan usage is off rather than signed in.
    std::fs::write(home.join("deny-plan"), "denied").unwrap();
    let start = accounts
        .start_graff_login("chatgpt-new")
        .await
        .expect("start denied ChatGPT");
    let poll = settle(&accounts, &start.login_id).await;
    assert_eq!(poll.status, AgentLoginStatus::Error);
    assert_eq!(
        poll.message.as_deref(),
        Some(harness_proto::CHATGPT_PLAN_OFF)
    );
    let chatgpt = accounts
        .list_graff_logins()
        .into_iter()
        .find(|row| row.id == "chatgpt-new")
        .unwrap();
    assert!(!chatgpt.signed_in);
    assert_eq!(chatgpt.plan_usage, Some(false));

    // Signing out runs `graff logout`: the session is cleared but graff keeps
    // its registration, so the next sign-in skips consent.
    let rows = accounts.sign_out_graff_login("chatgpt-new").await.unwrap();
    assert!(!rows[3].signed_in);
    assert_eq!(rows[3].plan_usage, None);
    let record = std::fs::read_to_string(home.join(".graff/credentials/chatgpt-new.json"))
        .expect("graff keeps the record");
    assert!(record.contains("oaiapp_fixture"), "{record}");

    // Z.AI prints no code. Cancelling kills graff and leaves the login that
    // was already there exactly as it was.
    let zai_credential = home.join(".zai/credentials/graff-oauth.json");
    std::fs::create_dir_all(zai_credential.parent().unwrap()).unwrap();
    std::fs::write(&zai_credential, "existing").unwrap();
    let start = accounts.start_graff_login("zai").await.expect("start zai");
    assert_eq!(start.url, "https://chat.z.ai/cli/authorize?flow=f1");
    assert_eq!(start.code, None);
    accounts.cancel_login(&start.login_id);
    assert!(accounts.poll_login(&start.login_id).await.is_err());
    assert_eq!(
        std::fs::read_to_string(&zai_credential).unwrap(),
        "existing"
    );

    // Signing out drops a sign-in still waiting on that provider, so it can't
    // write the credential back.
    let start = accounts
        .start_graff_login("zai")
        .await
        .expect("restart zai");
    let rows = accounts
        .sign_out_graff_login("zai")
        .await
        .expect("sign out zai");
    assert!(!rows[2].signed_in);
    assert!(!zai_credential.exists());
    assert!(accounts.poll_login(&start.login_id).await.is_err());

    // Claude Agent: no link; graff's answer comes back at once. With no
    // Claude Code login, CodeGraff's own Claude Code sign-in takes over (the
    // pasted code finishes it, then graff records the choice), and nothing
    // is recorded yet.
    std::fs::write(home.join("no-claude-login"), "").unwrap();
    let handoff = accounts
        .start_graff_login("claude-agent")
        .await
        .expect("hand off to the Claude Code sign-in");
    assert_eq!(handoff.mode, AgentLoginMode::PasteCode);
    assert!(
        handoff.url.starts_with("https://claude.ai/oauth/authorize"),
        "{}",
        handoff.url
    );
    assert!(!home.join(".graff/credentials/claude-agent.json").exists());
    accounts.cancel_login(&handoff.login_id);
    std::fs::remove_file(home.join("no-claude-login")).unwrap();
    let start = accounts
        .start_graff_login("claude-agent")
        .await
        .expect("start Claude Agent");
    assert!(start.url.is_empty() && start.code.is_none());
    let poll = settle(&accounts, &start.login_id).await;
    assert_eq!(poll.status, AgentLoginStatus::Done, "{:?}", poll.message);
    let rows = accounts
        .sign_out_graff_login("claude-agent")
        .await
        .expect("sign out Claude Agent");
    assert!(!rows[5].signed_in);
    assert!(!home.join(".graff/credentials/claude-agent.json").exists());

    // Sign out of xAI: gone, and the others are untouched.
    let rows = accounts
        .sign_out_graff_login("xai")
        .await
        .expect("sign out xai");
    assert!(rows.iter().all(|row| !row.signed_in));
    assert!(!home.join(".xai/credentials/graff-oauth.json").exists());

    // Only graff's own providers can be named.
    for other in ["codex", "codegraff", "../xai", ""] {
        assert!(
            accounts.start_graff_login(other).await.is_err(),
            "{other:?}"
        );
        assert!(
            accounts.sign_out_graff_login(other).await.is_err(),
            "{other:?}"
        );
    }
}
