//! Account entitlements: the single place that decides which paid or
//! restricted features an account may use.
//!
//! Every feature gate in the server must go through a function here rather
//! than reading config or account fields directly, so that when entitlements
//! come from somewhere else the call sites do not change.

use whispera_store::Account;

use crate::hosts::HostOwners;

/// True when `account` may own and use host devices (`role: "host"`, an
/// always-on box such as the homelab Whispera Server serving the Link API
/// over the relay).
///
/// Today this is fed only by the operator allowlist (`WHISPERA_HOST_OWNERS` /
/// `[hosts] owners`), so it is owner-only. Later a subscription tier will feed
/// it too (e.g. `owners.contains(..) || plan_includes_host(account)`); add
/// that here and nowhere else.
pub fn account_can_use_host(owners: &HostOwners, account: &Account) -> bool {
    owners.contains(&account.issuer, &account.subject)
}

/// True when `account` may use the hosted STT passthrough (`/v1/stt/*`),
/// which spends homelab GPU time on the account's audio.
///
/// Today this is fed only by the operator allowlist (`WHISPERA_STT_ACCOUNTS` /
/// `[stt] accounts`, same `issuer|subject` format as the host owners), so it
/// is owner-only. A subscription tier plugs in here and nowhere else.
pub fn account_can_use_hosted_stt(accounts: &HostOwners, account: &Account) -> bool {
    accounts.contains(&account.issuer, &account.subject)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn acc(issuer: &str, subject: &str) -> Account {
        Account {
            id: "a1".into(),
            issuer: issuer.into(),
            subject: subject.into(),
            created_at: 0,
        }
    }

    #[test]
    fn host_entitlement_follows_the_allowlist() {
        let owners = HostOwners::from_spec("https://clerk.example|user_owner").unwrap();
        assert!(account_can_use_host(
            &owners,
            &acc("https://clerk.example/", "user_owner")
        ));
        assert!(!account_can_use_host(
            &owners,
            &acc("https://clerk.example", "user_other")
        ));
        assert!(!account_can_use_host(
            &HostOwners::default(),
            &acc("static", "me")
        ));
    }

    #[test]
    fn hosted_stt_entitlement_follows_its_own_allowlist() {
        let stt = HostOwners::from_spec("https://clerk.example|user_owner").unwrap();
        let owner = acc("https://clerk.example", "user_owner");
        assert!(account_can_use_hosted_stt(&stt, &owner));
        assert!(!account_can_use_hosted_stt(
            &stt,
            &acc("https://clerk.example", "user_other")
        ));
        assert!(!account_can_use_hosted_stt(&HostOwners::default(), &owner));
    }
}
