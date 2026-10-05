//! Who things run as: /etc/passwd and /etc/group, read directly (a static
//! binary has no NSS, and the image only has files anyway).

use std::ffi::CString;

#[derive(Clone, Debug, PartialEq)]
pub struct User {
    pub name: String,
    pub uid: u32,
    pub gid: u32,
    pub home: String,
    pub shell: String,
    /// Supplementary groups, primary group included.
    pub groups: Vec<u32>,
}

pub fn parse_passwd(text: &str, name: &str) -> Option<(u32, u32, String, String)> {
    for line in text.lines() {
        let f: Vec<&str> = line.split(':').collect();
        if f.len() >= 7 && f[0] == name {
            let uid = f[2].parse().ok()?;
            let gid = f[3].parse().ok()?;
            return Some((uid, gid, f[5].to_string(), f[6].to_string()));
        }
    }
    None
}

pub fn parse_passwd_uid(text: &str, uid: u32) -> Option<String> {
    for line in text.lines() {
        let f: Vec<&str> = line.split(':').collect();
        if f.len() >= 7 && f[2].parse::<u32>().ok() == Some(uid) {
            return Some(f[0].to_string());
        }
    }
    None
}

pub fn parse_groups(text: &str, name: &str, primary: u32) -> Vec<u32> {
    let mut out = vec![primary];
    for line in text.lines() {
        let f: Vec<&str> = line.split(':').collect();
        if f.len() >= 4 && f[3].split(',').any(|m| m.trim() == name) {
            if let Ok(g) = f[2].parse::<u32>() {
                if !out.contains(&g) {
                    out.push(g);
                }
            }
        }
    }
    out
}

pub fn lookup(name: &str) -> Option<User> {
    let passwd = std::fs::read_to_string("/etc/passwd").ok()?;
    let (uid, gid, home, shell) = parse_passwd(&passwd, name)?;
    let group = std::fs::read_to_string("/etc/group").unwrap_or_default();
    Some(User {
        name: name.to_string(),
        uid,
        gid,
        home,
        shell,
        groups: parse_groups(&group, name, gid),
    })
}

pub fn lookup_uid(uid: u32) -> Option<User> {
    let passwd = std::fs::read_to_string("/etc/passwd").ok()?;
    let name = parse_passwd_uid(&passwd, uid)?;
    lookup(&name)
}

/// The identity requests run under.
#[derive(Clone, Debug)]
pub enum Identity {
    /// The agent is root and drops to this user for everything a model asks.
    Drop(User),
    /// The agent is not root (tests): things run as whoever it is.
    Same { name: String, home: String },
    /// The agent is root but the request user is missing: anything that
    /// would run or touch files is refused (never silently done as root).
    Missing(String),
}

impl Identity {
    pub fn name(&self) -> &str {
        match self {
            Identity::Drop(u) => &u.name,
            Identity::Same { name, .. } => name,
            Identity::Missing(_) => "(nobody)",
        }
    }
    pub fn home(&self) -> &str {
        match self {
            Identity::Drop(u) => &u.home,
            Identity::Same { home, .. } => home,
            Identity::Missing(_) => "/",
        }
    }
    pub fn uid(&self) -> Option<u32> {
        match self {
            Identity::Drop(u) => Some(u.uid),
            _ => None,
        }
    }
    pub fn usable(&self) -> Result<(), String> {
        match self {
            Identity::Missing(why) => Err(format!("refused: {why}")),
            _ => Ok(()),
        }
    }

    /// Resolve the configured user. When the agent is root and the user does
    /// not exist, there is deliberately no fallback to root.
    pub fn resolve(user: &str) -> Identity {
        if crate::sys::is_root() {
            match lookup(user) {
                Some(u) if u.uid != 0 => Identity::Drop(u),
                Some(_) => Identity::Missing(format!("user {user} is root; requests never run as root")),
                None => Identity::Missing(format!("user {user} does not exist in /etc/passwd")),
            }
        } else {
            let name = std::env::var("USER")
                .or_else(|_| std::env::var("LOGNAME"))
                .unwrap_or_else(|_| "me".into());
            let home = std::env::var("HOME").unwrap_or_else(|_| "/".into());
            Identity::Same { name, home }
        }
    }

    /// Resolve a path the way a request means it: `~` and relative paths are
    /// under the user's home.
    pub fn path(&self, p: &str) -> String {
        if p == "~" {
            return self.home().to_string();
        }
        if let Some(rest) = p.strip_prefix("~/") {
            return format!("{}/{}", self.home().trim_end_matches('/'), rest);
        }
        if p.starts_with('/') {
            return p.to_string();
        }
        format!("{}/{}", self.home().trim_end_matches('/'), p)
    }

    /// For the current (request) thread: check file access as this user.
    pub fn enter_fs(&self) -> Result<(), String> {
        match self {
            Identity::Drop(u) => crate::sys::thread_fs_identity(u.uid, u.gid, &u.groups)
                .map_err(|e| format!("could not switch to user {}: {e}", u.name)),
            Identity::Same { .. } => Ok(()),
            Identity::Missing(why) => Err(format!("refused: {why}")),
        }
    }
}

pub fn cstring(s: &str) -> Option<CString> {
    CString::new(s).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    const PASSWD: &str = "root:x:0:0:root:/root:/bin/bash\n\
        orbit:x:1001:1001:Orbit:/home/orbit:/bin/bash\n\
        broken:x:abc:1:::\n";
    const GROUP: &str = "root:x:0:\nvideo:x:44:orbit,other\naudio:x:29:other\norbit:x:1001:\ninput:x:105: orbit \n";

    #[test]
    fn finds_users_and_groups() {
        let (uid, gid, home, shell) = parse_passwd(PASSWD, "orbit").unwrap();
        assert_eq!((uid, gid, home.as_str(), shell.as_str()), (1001, 1001, "/home/orbit", "/bin/bash"));
        assert!(parse_passwd(PASSWD, "nobody").is_none());
        assert!(parse_passwd(PASSWD, "broken").is_none());
        assert_eq!(parse_groups(GROUP, "orbit", 1001), vec![1001, 44, 105]);
        assert_eq!(parse_passwd_uid(PASSWD, 1001).as_deref(), Some("orbit"));
    }

    #[test]
    fn paths_resolve_under_home() {
        let id = Identity::Same { name: "orbit".into(), home: "/home/orbit".into() };
        assert_eq!(id.path("~"), "/home/orbit");
        assert_eq!(id.path("~/a/b"), "/home/orbit/a/b");
        assert_eq!(id.path("notes.txt"), "/home/orbit/notes.txt");
        assert_eq!(id.path("/etc/hosts"), "/etc/hosts");
    }
}
