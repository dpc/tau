use std::cell::Cell;

use super::*;

/// Identity lookup cannot extend a token's lifetime or invent an expiry.
#[tokio::test]
async fn grok_login_uses_receipt_time_despite_slow_userinfo() {
    for (expires_in, expected) in [(Some(5), Some(7_000)), (None, None)] {
        let clock = Cell::new(2_000);
        let credential = complete_login(
            TokenResponse {
                access_token: "new-access".into(),
                refresh_token: Some("new-refresh".into()),
                expires_in,
            },
            || clock.get(),
            async |access_token| {
                assert_eq!(access_token, "new-access");
                clock.set(8_000);
                Ok("validated-subject".into())
            },
        )
        .await
        .expect("login credential");
        assert_eq!(credential.subject(), "validated-subject");
        assert_eq!(credential.expires_at_ms(), expected);
        assert_eq!(credential.is_expired(clock.get()), expires_in.is_some());
    }
}
