//! Who may edit a deck besides the admins. `decks/<name>/.members` holds one
//! login name per line; absent or empty means admins only. A non-admin who
//! creates a deck becomes its first member (`App::create_for`), and the share
//! endpoint (`api::add_member`) adds more. It is a dotfile, so the public
//! player (`ServeDir` behind `no_dotfiles` in `main.rs`) never serves it and
//! `export.zip` never packs it. Admins are `SLIDES_ADMINS` (`auth.rs`).

use std::io;
use std::path::{Path, PathBuf};

fn file(root: &Path, deck: &str) -> PathBuf {
    root.join("decks").join(deck).join(".members")
}

/// A login name as the proxy (or a share request) spells it.
pub fn valid_user(s: &str) -> bool {
    !s.is_empty() && s.len() <= 64 && s.chars().all(|c| c.is_alphanumeric() || "._-@".contains(c))
}

/// The deck's members, in file order. Missing file ⇒ none.
pub fn list(root: &Path, deck: &str) -> Vec<String> {
    std::fs::read_to_string(file(root, deck))
        .map(|s| s.lines().map(str::trim).filter(|l| !l.is_empty()).map(String::from).collect())
        .unwrap_or_default()
}

fn save(root: &Path, deck: &str, members: &[String]) -> io::Result<()> {
    let path = file(root, deck);
    if members.is_empty() {
        return match std::fs::remove_file(&path) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
            _ => Ok(()),
        };
    }
    let mut text = members.join("\n");
    text.push('\n');
    let tmp = path.with_extension("members.tmp");
    std::fs::write(&tmp, text)?;
    std::fs::rename(tmp, path)
}

/// Adds `user` (idempotent); returns the members afterwards.
pub fn add(root: &Path, deck: &str, user: &str) -> io::Result<Vec<String>> {
    let mut m = list(root, deck);
    if !m.iter().any(|u| u == user) {
        m.push(user.to_string());
        save(root, deck, &m)?;
    }
    Ok(m)
}

/// Removes `user`; returns the members afterwards (unchanged if absent).
pub fn remove(root: &Path, deck: &str, user: &str) -> io::Result<Vec<String>> {
    let mut m = list(root, deck);
    let n = m.len();
    m.retain(|u| u != user);
    if m.len() != n {
        save(root, deck, &m)?;
    }
    Ok(m)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn members_round_trip() {
        let root = std::env::temp_dir().join(format!("slides-members-{}", std::process::id()));
        std::fs::create_dir_all(root.join("decks/talk")).unwrap();
        assert!(list(&root, "talk").is_empty());
        assert_eq!(add(&root, "talk", "tom").unwrap(), vec!["tom"]);
        assert_eq!(add(&root, "talk", "tom").unwrap(), vec!["tom"], "idempotent");
        assert_eq!(add(&root, "talk", "ann").unwrap(), vec!["tom", "ann"]);
        assert_eq!(list(&root, "talk"), vec!["tom", "ann"]);
        assert_eq!(remove(&root, "talk", "tom").unwrap(), vec!["ann"]);
        assert_eq!(remove(&root, "talk", "ann").unwrap(), Vec::<String>::new());
        assert!(!file(&root, "talk").exists(), "an empty list leaves no file");
        assert!(valid_user("tom") && valid_user("a.b-c_d@x") && !valid_user("") && !valid_user("a b"));
        std::fs::remove_dir_all(root).unwrap();
    }
}
