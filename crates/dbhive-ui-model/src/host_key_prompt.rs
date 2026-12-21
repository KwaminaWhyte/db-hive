//! Asking before an SSH server's host key is trusted.
//!
//! The first time a tunnel reaches a server, `dbhive-core` refuses its key
//! with [`DbError::UnknownHostKey`] and stores nothing. This module turns
//! that error into the words of the question: which server, which key, and
//! what the person should compare it against. Accepting records the key
//! (`dbhive_core::ssh::trust_host_key`) and the connect is tried again.
//!
//! A place that cannot show the question (the editor's Test button, the
//! reconnect overlay) uses [`HostKeyPrompt::approve_first_message`] instead,
//! which says where the key can be approved.

use dbhive_core::models::{DbError, UnknownHostKey};

/// The "trust this server?" question for one unapproved host key.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostKeyPrompt {
    pub host: String,
    pub port: u16,
    /// The key algorithm, e.g. `ssh-ed25519`.
    pub key_type: String,
    /// The SHA256 fingerprint as the store keeps it (no `SHA256:` prefix).
    pub fingerprint: String,
}

impl HostKeyPrompt {
    pub fn new(key: &UnknownHostKey) -> Self {
        Self {
            host: key.host.clone(),
            port: key.port,
            key_type: key.key_type.clone(),
            fingerprint: key.fingerprint.clone(),
        }
    }

    /// The prompt for `error`, when it is an unapproved host key. Any other
    /// error (a changed key included) is not a question and yields `None`.
    pub fn from_error(error: &DbError) -> Option<Self> {
        error.unknown_host_key().map(Self::new)
    }

    /// `host:port`, with an IPv6 host in brackets so the port stays readable.
    pub fn address(&self) -> String {
        if self.host.contains(':') {
            format!("[{}]:{}", self.host, self.port)
        } else {
            format!("{}:{}", self.host, self.port)
        }
    }

    /// The fingerprint the way `ssh-keygen -lf` prints it, so it can be
    /// compared character for character.
    pub fn shown_fingerprint(&self) -> String {
        format!("SHA256:{}", self.fingerprint.trim_start_matches("SHA256:"))
    }

    pub fn title(&self) -> String {
        "Trust this SSH server?".to_string()
    }

    /// The body of the question. The fingerprint is on a line of its own.
    pub fn message(&self) -> String {
        format!(
            "This is the first connection to {}. Its {} key fingerprint is:\n\n{}\n\n\
             Accept only if it matches the fingerprint the server's administrator gave you. \
             A different key can mean someone is intercepting the connection.",
            self.address(),
            self.key_type,
            self.shown_fingerprint()
        )
    }

    /// The accept button.
    pub fn accept_label(&self) -> String {
        "Trust and connect".to_string()
    }

    /// Shown after the question was declined: a plain statement, not an
    /// error.
    pub fn declined_message(&self) -> String {
        format!(
            "Not connected. The host key of {} was not trusted.",
            self.address()
        )
    }

    /// For a place that cannot ask: what happened, and where to approve the
    /// key.
    pub fn approve_first_message(&self) -> String {
        format!(
            "The SSH server {} has a host key that has not been approved yet ({}, {}). \
             Connect once from the connections list to approve the key, then try again.",
            self.address(),
            self.key_type,
            self.shown_fingerprint()
        )
    }

    /// For the editor's Test button, which cannot ask either and may be
    /// looking at a connection that is not saved yet.
    pub fn test_blocked_message(&self) -> String {
        format!(
            "Not tested. The SSH server {} has a host key that has not been approved yet \
             ({}, {}). Save this connection and connect once from the connections list to \
             approve the key; the test works after that.",
            self.address(),
            self.key_type,
            self.shown_fingerprint()
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key() -> UnknownHostKey {
        UnknownHostKey {
            host: "bastion.example.com".to_string(),
            port: 2222,
            key_type: "ssh-ed25519".to_string(),
            fingerprint: "nThbg6kXUpJWGl7E1IGOCspRomTxdCARLviKw6E5SY8".to_string(),
        }
    }

    #[test]
    fn only_an_unknown_host_key_error_becomes_a_prompt() {
        let prompt = HostKeyPrompt::from_error(&DbError::UnknownHostKey(key())).unwrap();
        assert_eq!(prompt, HostKeyPrompt::new(&key()));
        assert!(HostKeyPrompt::from_error(&DbError::ConnectionError(
            "Host key for bastion.example.com:2222 has CHANGED".to_string()
        ))
        .is_none());
        assert!(HostKeyPrompt::from_error(&DbError::AuthError("no".to_string())).is_none());
    }

    #[test]
    fn the_message_shows_the_server_the_key_and_what_to_compare() {
        let prompt = HostKeyPrompt::new(&key());
        assert_eq!(prompt.title(), "Trust this SSH server?");
        let message = prompt.message();
        assert!(message.contains("bastion.example.com:2222"), "{message}");
        assert!(message.contains("ssh-ed25519"), "{message}");
        assert!(
            message.contains("SHA256:nThbg6kXUpJWGl7E1IGOCspRomTxdCARLviKw6E5SY8"),
            "{message}"
        );
        assert!(
            message.contains(
                "Accept only if it matches the fingerprint the server's administrator gave you"
            ),
            "{message}"
        );
        // The fingerprint stands alone on its line, easy to compare.
        assert!(message
            .lines()
            .any(|l| l == "SHA256:nThbg6kXUpJWGl7E1IGOCspRomTxdCARLviKw6E5SY8"));
        assert_eq!(prompt.accept_label(), "Trust and connect");
    }

    #[test]
    fn declining_reads_as_a_choice_not_a_failure() {
        let declined = HostKeyPrompt::new(&key()).declined_message();
        assert!(declined.starts_with("Not connected."), "{declined}");
        assert!(declined.contains("bastion.example.com:2222"));
        let lower = declined.to_lowercase();
        assert!(!lower.contains("error") && !lower.contains("failed"));
    }

    #[test]
    fn a_place_that_cannot_ask_says_where_to_approve() {
        let text = HostKeyPrompt::new(&key()).approve_first_message();
        assert!(text.contains("bastion.example.com:2222"), "{text}");
        assert!(text.contains("ssh-ed25519") && text.contains("SHA256:nThbg6kX"));
        assert!(text.contains("Connect once from the connections list to approve the key"));

        let test = HostKeyPrompt::new(&key()).test_blocked_message();
        assert!(test.starts_with("Not tested."), "{test}");
        assert!(test.contains("bastion.example.com:2222") && test.contains("SHA256:nThbg6kX"));
        assert!(
            test.contains("connect once from the connections list"),
            "{test}"
        );
    }

    #[test]
    fn an_ipv6_host_keeps_its_port_readable() {
        let mut k = key();
        k.host = "2001:db8::1".to_string();
        k.port = 22;
        let prompt = HostKeyPrompt::new(&k);
        assert_eq!(prompt.address(), "[2001:db8::1]:22");
        assert!(prompt.message().contains("[2001:db8::1]:22"));
    }
}
