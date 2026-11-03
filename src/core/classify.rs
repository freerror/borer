//! Work out *why* an ssh process died from its stderr. ssh exits 255 for every
//! connection-level error, so the message text is the only signal we have.
//! (Matches OpenSSH 9.x wording; `LC_ALL=C` is set on the child.)
use super::model::Kind;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FailKind {
    AuthDenied,
    HostKeyUnknown,
    HostKeyChanged,
    ForwardFailed,
    ConnectTimeout,
    Refused,
    Unreachable,
    Dropped,
    Other,
}

impl FailKind {
    pub fn label(self) -> &'static str {
        match self {
            FailKind::AuthDenied => "Auth denied",
            FailKind::HostKeyUnknown => "Unknown host",
            FailKind::HostKeyChanged => "Host key changed",
            FailKind::ForwardFailed => "Forward failed",
            FailKind::ConnectTimeout => "Timed out",
            FailKind::Refused => "Refused",
            FailKind::Unreachable => "Unreachable",
            FailKind::Dropped => "Dropped",
            FailKind::Other => "Error",
        }
    }

    /// Whether auto-reconnect should try again. Credential and host-key
    /// problems never fix themselves; a failed *remote* bind often does (the
    /// previous session's listener lingers on the server for a while).
    pub fn retryable(self, tunnel: Kind) -> bool {
        match self {
            FailKind::AuthDenied | FailKind::HostKeyUnknown | FailKind::HostKeyChanged => false,
            FailKind::ForwardFailed => tunnel == Kind::Remote,
            _ => true,
        }
    }
}

/// Ordered by priority: the first rule with any matching line wins, so e.g.
/// "Permission denied" beats the "Connection closed" that follows it.
const RULES: &[(FailKind, &[&str])] = &[
    (FailKind::HostKeyChanged, &["REMOTE HOST IDENTIFICATION HAS CHANGED"]),
    (
        FailKind::HostKeyUnknown,
        &["host key is known for", "Host key verification failed"],
    ),
    // Before AuthDenied: a bind error can also say "Permission denied" (ports < 1024).
    (
        FailKind::ForwardFailed,
        &[
            "Address already in use",
            "cannot listen to port",
            "remote port forwarding failed",
            "Could not request local forwarding",
        ],
    ),
    (FailKind::AuthDenied, &["Permission denied", "Too many authentication failures"]),
    (FailKind::ConnectTimeout, &["timed out"]),
    (FailKind::Refused, &["Connection refused"]),
    (
        FailKind::Unreachable,
        &["No route to host", "Network is unreachable", "Could not resolve hostname"],
    ),
    (
        FailKind::Dropped,
        &[
            "Connection reset",
            "closed by remote host",
            "Connection closed by",
            "Broken pipe",
            "not responding",
            "kex_exchange_identification",
        ],
    ),
];

/// Failures where we cannot say what happened or what to do about it, so the
/// user is asked instead of silently retrying: unrecognised errors, and drops
/// that happen right after connecting (limits, bans, flapping).
pub fn is_uncertain(kind: FailKind, uptime: std::time::Duration) -> bool {
    match kind {
        FailKind::Other => true,
        FailKind::Dropped => uptime < std::time::Duration::from_secs(5),
        _ => false,
    }
}

pub fn classify<S: AsRef<str>>(lines: &[S]) -> FailKind {
    RULES
        .iter()
        .find(|(_, pats)| lines.iter().any(|l| pats.iter().any(|p| l.as_ref().contains(p))))
        .map_or(FailKind::Other, |(k, _)| *k)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn c(s: &str) -> FailKind {
        classify(&s.lines().collect::<Vec<_>>())
    }

    #[test]
    fn real_world_messages() {
        use FailKind::*;
        assert_eq!(c("ssh: connect to host 127.0.0.1 port 1: Connection refused"), Refused);
        assert_eq!(c("ssh: connect to host 203.0.113.1 port 22: Connection timed out"), ConnectTimeout);
        assert_eq!(c("ssh: connect to host 203.0.113.9 port 22: No route to host"), Unreachable);
        assert_eq!(c("ssh: Could not resolve hostname nope: Name or service not known"), Unreachable);
        assert_eq!(c("kex_exchange_identification: read: Connection reset by peer\nConnection reset by 192.0.2.4 port 22"), Dropped);
        assert_eq!(c("Timeout, server 192.0.2.4 not responding."), Dropped);
        assert_eq!(c("Connection to 192.0.2.4 closed by remote host."), Dropped);
        assert_eq!(c("bind [127.0.0.1]:18080: Address already in use\nCould not request local forwarding."), ForwardFailed);
        assert_eq!(c("Warning: remote port forwarding failed for listen port 9"), ForwardFailed);
        assert_eq!(c("@@@ WARNING: REMOTE HOST IDENTIFICATION HAS CHANGED! @@@\nHost key verification failed."), HostKeyChanged);
        assert_eq!(c("No ED25519 host key is known for [127.0.0.1]:2299 and you have requested strict checking.\nHost key verification failed."), HostKeyUnknown);
        assert_eq!(c("ruser@h: Permission denied (publickey,password)."), AuthDenied);
        assert_eq!(c("something weird"), Other);
    }

    #[test]
    fn auth_beats_trailing_close() {
        assert_eq!(
            c("user@h: Permission denied (publickey).\nConnection closed by 192.0.2.4 port 22"),
            FailKind::AuthDenied
        );
    }

    #[test]
    fn uncertainty() {
        use std::time::Duration as D;
        assert!(is_uncertain(FailKind::Other, D::from_secs(900)));
        assert!(is_uncertain(FailKind::Dropped, D::ZERO));
        assert!(!is_uncertain(FailKind::Dropped, D::from_secs(60)));
        assert!(!is_uncertain(FailKind::Refused, D::ZERO));
        assert!(!is_uncertain(FailKind::AuthDenied, D::ZERO));
    }

    #[test]
    fn retry_policy() {
        assert!(!FailKind::AuthDenied.retryable(Kind::Dynamic));
        assert!(!FailKind::HostKeyChanged.retryable(Kind::Remote));
        assert!(!FailKind::ForwardFailed.retryable(Kind::Local));
        assert!(FailKind::ForwardFailed.retryable(Kind::Remote));
        assert!(FailKind::ConnectTimeout.retryable(Kind::Local));
        assert!(FailKind::Dropped.retryable(Kind::Dynamic));
    }
}
