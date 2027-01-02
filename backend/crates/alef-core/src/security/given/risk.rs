// SPDX-License-Identifier: MIT OR Apache-2.0
//! What makes a right risky, read from the words of its scope (`Right::risk`).

/// A scope that is the whole disk, the whole home folder, or a folder right under the root of a disk
/// (`/home/**`, `C:/Users/**`) that holds the homes of everyone. The scope is read as the words it
/// is written in, so `.` and doubled separators are dropped and `..` is risky whatever it leads to.
pub(crate) fn reaches_everything(scope: &str) -> bool {
    let scope = scope.replace('\\', "/");
    if scope.starts_with("//") {
        return true;
    }
    let parts: Vec<&str> = scope
        .split('/')
        .filter(|part| !part.is_empty() && *part != ".")
        .collect();
    if parts.contains(&"..") {
        return true;
    }
    let wildcard = parts.iter().position(|part| part.contains('*'));
    let literal = &parts[..wildcard.unwrap_or(parts.len())];
    let drive = literal.first().is_some_and(|first| {
        first.len() == 2 && first.as_bytes()[0].is_ascii_alphabetic() && first.ends_with(':')
    });
    let literal = if drive { &literal[1..] } else { literal };
    let rooted = drive || scope.starts_with('/');
    match literal {
        [] | ["$HOME" | "$DISKS"] => true,
        [_] => rooted && wildcard.is_some(),
        _ => false,
    }
}

/// A URL scope whose host is a wildcard.
pub(super) fn any_address(scope: &str) -> bool {
    let Some((_, rest)) = scope.split_once("://") else {
        return false;
    };
    rest.split('/').next() == Some("*")
}

/// A socket scope whose host is a wildcard (`tcp:*:*`, `udp:*:80`).
pub(crate) fn any_socket_host(scope: &str) -> bool {
    let Some((_, rest)) = scope.split_once(':') else {
        return false;
    };
    let host = if rest.starts_with('[') {
        let Some(end) = rest.find(']') else {
            return false;
        };
        &rest[..=end]
    } else {
        let Some((host, _)) = rest.rsplit_once(':') else {
            return false;
        };
        host
    };
    host == "*"
}
