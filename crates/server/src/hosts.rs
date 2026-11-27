//! Host-device owner allowlist.
//!
//! A host device (`role: "host"`) is an always-on box, such as a homelab
//! shell, that serves the Link API over the relay. Only accounts listed here
//! may register one, and a host device whose account is not (or no longer)
//! listed cannot authenticate, does not appear in listings and cannot be sent
//! to. Empty = no account may own a host (default-closed).
//!
//! An entry is `issuer|subject`, exactly the account identity the account
//! authenticator yields: `static|<account>` for a static-token account, or
//! `<OIDC iss>|<OIDC sub>` (e.g. `https://x.clerk.accounts.dev|user_2abc`).
//! A trailing `/` on the issuer is ignored on both sides.

use std::collections::HashSet;

use whispera_store::{Device, Store};

/// Parsed allowlist of `(issuer, subject)` pairs.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct HostOwners {
    set: HashSet<(String, String)>,
}

fn norm_issuer(issuer: &str) -> &str {
    issuer.trim_end_matches('/')
}

impl HostOwners {
    /// Build from `issuer|subject` strings. Rejects entries without a `|` or
    /// with an empty issuer or subject. The split is at the first `|`.
    pub fn parse<I, S>(entries: I) -> Result<Self, String>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        let mut set = HashSet::new();
        for e in entries {
            let e = e.as_ref().trim();
            if e.is_empty() {
                continue;
            }
            let (iss, sub) = e
                .split_once('|')
                .ok_or_else(|| format!("host owner {e:?} must be issuer|subject"))?;
            let (iss, sub) = (norm_issuer(iss.trim()), sub.trim());
            if iss.is_empty() || sub.is_empty() {
                return Err(format!(
                    "host owner {e:?} must be issuer|subject (both non-empty)"
                ));
            }
            set.insert((iss.to_string(), sub.to_string()));
        }
        Ok(Self { set })
    }

    /// Parse the env form: comma-separated `issuer|subject` entries.
    pub fn from_spec(spec: &str) -> Result<Self, String> {
        Self::parse(spec.split(','))
    }

    pub fn is_empty(&self) -> bool {
        self.set.is_empty()
    }

    pub fn len(&self) -> usize {
        self.set.len()
    }

    /// True when `(issuer, subject)` may own host devices.
    pub fn contains(&self, issuer: &str, subject: &str) -> bool {
        self.set
            .contains(&(norm_issuer(issuer).to_string(), subject.to_string()))
    }

    /// True when the account with internal id `account_id` may own host
    /// devices, as decided by [`crate::entitlements::account_can_use_host`].
    /// Unknown accounts are not allowed.
    pub async fn allows_account(
        &self,
        store: &Store,
        account_id: &str,
    ) -> whispera_store::Result<bool> {
        Ok(match store.get_account(account_id).await? {
            Some(a) => crate::entitlements::account_can_use_host(self, &a),
            None => false,
        })
    }

    /// True unless `d` is a host device whose account may not own hosts.
    pub async fn device_allowed(&self, store: &Store, d: &Device) -> whispera_store::Result<bool> {
        if !d.is_host() {
            return Ok(true);
        }
        self.allows_account(store, &d.account_id).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_and_contains() {
        let h = HostOwners::from_spec(" static|owner , https://x.clerk.accounts.dev/|user_2abc,,")
            .unwrap();
        assert_eq!(h.len(), 2);
        assert!(h.contains("static", "owner"));
        assert!(h.contains("https://x.clerk.accounts.dev", "user_2abc"));
        assert!(h.contains("https://x.clerk.accounts.dev/", "user_2abc"));
        assert!(!h.contains("static", "other"));
        assert!(!h.contains("https://y.clerk.accounts.dev", "user_2abc"));
        // The subject may contain '|'; the split is at the first one.
        assert!(HostOwners::from_spec("static|a|b")
            .unwrap()
            .contains("static", "a|b"));
    }

    #[test]
    fn empty_is_closed_and_bad_entries_rejected() {
        assert!(HostOwners::from_spec("").unwrap().is_empty());
        assert!(HostOwners::default().is_empty());
        for bad in ["owner", "|owner", "static|", " | "] {
            assert!(HostOwners::from_spec(bad).is_err(), "{bad}");
        }
    }
}
