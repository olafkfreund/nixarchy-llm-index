use std::borrow::Cow;
use std::path::Path;
use std::sync::LazyLock;

pub const BUILTIN: &[&str] = &[
    ".env*",
    "*.pem",
    "*.key",
    "id_rsa*",
    "id_dsa*",
    "id_ecdsa*",
    "id_ed25519*",
    "*.p12",
    "*.pfx",
    "*.kdbx",
    "*.age",
    ".netrc",
    ".git-credentials",
    ".npmrc",
    ".pypirc",
    ".docker/config.json",
    ".cargo/credentials*",
    "nix.conf",
    "rclone.conf",
    ".config/containers/auth.json",
    "credentials.tfrc.json",
    "secrets.yaml",
    "secrets.yml",
    "secrets.json",
    "credentials.json",
    "service-account*.json",
    ".ssh/",
    ".gnupg/",
    ".password-store/",
    ".aws/",
    ".azure/",
    ".kube/",
    ".config/gcloud/",
    ".config/gh/",
    ".config/glab-cli/",
    ".config/github-copilot/",
    ".config/sops/",
    ".config/age/",
    ".local/share/keyrings/",
    ".claude/",
    ".codex/",
    ".gemini/",
    ".antigravity/",
    ".config/Antigravity/",
    ".mozilla/",
    ".thunderbird/",
    ".config/google-chrome/",
    ".config/chromium/",
    ".config/BraveSoftware/",
    ".config/vivaldi/",
    "/run/",
    "/proc/",
    "/sys/",
];

struct Part {
    text: Box<str>,
    has_glob: bool,
}

impl Part {
    fn parse(text: &str) -> Self {
        Self {
            text: text.into(),
            has_glob: text.contains('*'),
        }
    }

    fn matches(&self, value: &str) -> bool {
        if self.has_glob {
            glob_component(&self.text, value)
        } else {
            &*self.text == value
        }
    }
}

struct Pattern {
    raw: &'static str,
    parts: Box<[Part]>,
    first_byte: Option<u8>,
    anchored: bool,
    directory: bool,
}

impl Pattern {
    fn parse(raw: &'static str) -> Self {
        let lower = raw.to_lowercase();
        let anchored = lower.starts_with('/');
        let directory = lower.ends_with('/');
        let parts: Box<[Part]> = lower
            .trim_matches('/')
            .split('/')
            .map(Part::parse)
            .collect();
        let first_byte = parts
            .first()
            .and_then(|part| part.text.as_bytes().first().copied())
            .filter(|&b| b != b'*');
        Self {
            raw,
            parts,
            first_byte,
            anchored,
            directory,
        }
    }
}

static PATTERNS: LazyLock<Vec<Pattern>> =
    LazyLock::new(|| BUILTIN.iter().map(|&p| Pattern::parse(p)).collect());

fn lowercase(s: &str) -> Cow<'_, str> {
    if s.bytes().all(|b| b.is_ascii() && !b.is_ascii_uppercase()) {
        Cow::Borrowed(s)
    } else {
        Cow::Owned(s.to_lowercase())
    }
}

fn lowercase_path(path: &Path) -> Cow<'_, str> {
    match path.to_str() {
        Some(s) => lowercase(s),
        None => Cow::Owned(path.to_string_lossy().to_lowercase()),
    }
}

/// Match built-in patterns against an absolute path without touching the filesystem.
pub fn denied(abspath: &str, state_dir: &Path, lifts: &[String]) -> bool {
    if !crate::config::normal_absolute(Path::new(abspath)) {
        return true;
    }
    let path = lowercase(abspath);
    let state = lowercase_path(state_dir);
    if Path::new(path.as_ref()).starts_with(Path::new(state.as_ref())) {
        return true;
    }
    // A match on any run of components denies that file or directory and everything below
    // it (gitignore semantics); a trailing `/` additionally requires the match to be a
    // directory, i.e. not the last component.
    let mut tail = path.trim_start_matches('/').split('/');
    let mut at_start = true;
    while let Some(part) = tail.next() {
        let part_first = part.as_bytes().first().copied();
        for pattern in PATTERNS.iter() {
            if (pattern.anchored && !at_start)
                || pattern.first_byte.is_some_and(|b| part_first != Some(b))
            {
                continue;
            }
            if matches(part, &tail, pattern)
                && !lifts
                    .iter()
                    .any(|lift| lift.eq_ignore_ascii_case(pattern.raw))
            {
                return true;
            }
        }
        at_start = false;
    }
    false
}

fn matches(part: &str, tail: &std::str::Split<'_, char>, pattern: &Pattern) -> bool {
    let Some(first) = pattern.parts.first() else {
        return false;
    };
    if !first.matches(part) {
        return false;
    }
    let mut rest = tail.clone();
    pattern.parts[1..]
        .iter()
        .all(|pat| rest.next().is_some_and(|p| pat.matches(p)))
        && (!pattern.directory || rest.next().is_some())
}

fn glob_component(pattern: &str, value: &str) -> bool {
    let mut pieces = pattern.split('*');
    let first = pieces.next().unwrap_or("");
    let Some(last) = pieces.next_back() else {
        return pattern == value;
    };
    let Some(mut remaining) = value.strip_prefix(first) else {
        return false;
    };
    for piece in pieces {
        let Some(pos) = remaining.find(piece) else {
            return false;
        };
        remaining = &remaining[pos + piece.len()..];
    }
    remaining.ends_with(last)
}

#[cfg(test)]
mod reference {
    use std::path::Path;

    use super::BUILTIN;

    pub fn denied(abspath: &str, state_dir: &Path, lifts: &[String]) -> bool {
        if !crate::config::normal_absolute(Path::new(abspath)) {
            return true;
        }
        if Path::new(&abspath.to_lowercase())
            .starts_with(Path::new(&state_dir.to_string_lossy().to_lowercase()))
        {
            return true;
        }
        BUILTIN.iter().any(|pattern| {
            !lifts.iter().any(|lift| lift.eq_ignore_ascii_case(pattern))
                && matches(abspath, pattern)
        })
    }

    pub fn matches(abspath: &str, pattern: &str) -> bool {
        let path = abspath.to_lowercase();
        let pattern = pattern.to_lowercase();
        let anchored = pattern.starts_with('/');
        let directory = pattern.ends_with('/');
        let parts: Vec<_> = pattern.trim_matches('/').split('/').collect();
        let path_parts: Vec<_> = path.trim_start_matches('/').split('/').collect();
        if parts.len() > path_parts.len() {
            return false;
        }
        let starts = if anchored {
            0..1
        } else {
            0..path_parts.len() - parts.len() + 1
        };
        // A match on any run of components denies that file or directory and everything below
        // it (gitignore semantics); a trailing `/` additionally requires the match to be a
        // directory, i.e. not the last component.
        starts.into_iter().any(|start| {
            (!directory || start + parts.len() < path_parts.len())
                && parts
                    .iter()
                    .zip(&path_parts[start..])
                    .all(|(pat, part)| glob_component(pat, part))
        })
    }

    pub fn glob_component(pattern: &str, value: &str) -> bool {
        let pieces: Vec<_> = pattern.split('*').collect();
        if pieces.len() == 1 {
            return pattern == value;
        }
        let mut remaining = value;
        if !remaining.starts_with(pieces[0]) {
            return false;
        }
        remaining = &remaining[pieces[0].len()..];
        for piece in &pieces[1..pieces.len() - 1] {
            let Some(pos) = remaining.find(piece) else {
                return false;
            };
            remaining = &remaining[pos + piece.len()..];
        }
        remaining.ends_with(pieces[pieces.len() - 1])
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builtin_patterns() {
        let state = Path::new("/home/x/.local/state/llm-index");
        let denied = |path| denied(path, state, &[]);
        assert!(denied("/home/x/.config/gcloud/creds"));
        assert!(denied("/home/x/.CONFIG/GCLOUD/x"));
        assert!(!denied("/home/x/id_map.rs"));
        assert!(denied("/home/x/id_ed25519"));
        assert!(denied("/home/x/.ssh/sub/file"));
        assert!(denied("/run/user/1000/agenix/x"));
        assert!(denied("/run/x"));
        assert!(!denied("/home/x/run/x"));
        assert!(denied("/home/x/.local/state/llm-index/data"));
        assert!(denied("/home/x//.ssh/key"));
        // patterns without a trailing slash also deny directories they name, and their contents
        assert!(denied("/home/x/proj/.envs/.production/.django"));
        assert!(denied("/home/x/id_rsa.d/work"));
        assert!(denied("/home/x/.cargo/credentials.d/token"));
        assert!(!denied("/home/x/envs/file"));
        assert!(denied("/home/x/.config/nix/nix.conf"));
        assert!(denied("/home/x/.config/age/keys.txt"));
        assert!(denied("/home/x/.config/rclone/rclone.conf"));
        assert!(denied("/home/x/.config/containers/auth.json"));
        assert!(denied("/home/x/.terraform.d/credentials.tfrc.json"));
        assert!(denied("/home/x/.config/glab-cli/config.yml"));
        assert!(denied("/home/x/.config/github-copilot/hosts.json"));
        assert!(denied("/home/x/proj/secrets.yaml"));
        assert!(denied("/home/x/proj/secrets.yml"));
        assert!(denied("/home/x/proj/secrets.json"));
        assert!(denied("/home/x/proj/credentials.json"));
        assert!(denied("/home/x/proj/service-account-prod.json"));
    }

    fn mix_case(s: &str) -> String {
        s.chars()
            .enumerate()
            .map(|(i, c)| {
                if i % 2 == 0 {
                    c.to_ascii_uppercase()
                } else {
                    c.to_ascii_lowercase()
                }
            })
            .collect()
    }

    #[test]
    fn denied_matches_reference() {
        let check = |path: &str, state: &Path, lifts: &[String]| {
            let expected = reference::denied(path, state, lifts);
            let actual = denied(path, state, lifts);
            assert_eq!(
                actual, expected,
                "mismatch for path={path:?} state={state:?} lifts={lifts:?}"
            );
        };

        let state = Path::new("/home/x/.local/state/llm-index");

        // 1. Every existing deny test path, with no lift and with each lift matching it.
        let existing_paths = [
            "/home/x/.config/gcloud/creds",
            "/home/x/.CONFIG/GCLOUD/x",
            "/home/x/id_map.rs",
            "/home/x/id_ed25519",
            "/home/x/.ssh/sub/file",
            "/run/user/1000/agenix/x",
            "/run/x",
            "/home/x/run/x",
            "/home/x/.local/state/llm-index/data",
            "/home/x//.ssh/key",
            "/home/x/proj/.envs/.production/.django",
            "/home/x/id_rsa.d/work",
            "/home/x/.cargo/credentials.d/token",
            "/home/x/envs/file",
            "/home/x/.config/nix/nix.conf",
            "/home/x/.config/age/keys.txt",
            "/home/x/.config/rclone/rclone.conf",
            "/home/x/.config/containers/auth.json",
            "/home/x/.terraform.d/credentials.tfrc.json",
            "/home/x/.config/glab-cli/config.yml",
            "/home/x/.config/github-copilot/hosts.json",
            "/home/x/proj/secrets.yaml",
            "/home/x/proj/secrets.yml",
            "/home/x/proj/secrets.json",
            "/home/x/proj/credentials.json",
            "/home/x/proj/service-account-prod.json",
        ];
        for path in existing_paths {
            check(path, state, &[]);
            for &pat in BUILTIN {
                if reference::matches(path, pat) {
                    check(path, state, &[pat.to_string()]);
                    check(path, state, &[pat.to_ascii_uppercase()]);
                }
            }
        }

        // 2. For every BUILTIN pattern: start, middle, end, directory-only as last
        // component, mixed case, Unicode (İ, K and Kelvin sign K), and empty wildcard.
        for &pat in BUILTIN {
            let body = pat.trim_matches('/').replace('*', "foo");
            let mixed = mix_case(&body);
            let unicode_body = body.replace('i', "\u{0130}").replace('k', "\u{212a}");
            let mut cases = vec![
                format!("/{body}/tail"),
                format!("/a/b/{body}/c/d"),
                format!("/a/b/{body}"),
                format!("/{body}"),
                format!("/{mixed}/tail"),
                format!("/A/B/{mixed}/C"),
                format!("/A/B/{mixed}"),
                format!("/\u{0130}/{body}/K"),
                format!("/a/{unicode_body}/b"),
                format!("/{unicode_body}/b"),
                format!("/a/{unicode_body}"),
            ];
            if pat.contains('*') {
                let empty_star = pat.trim_matches('/').replace('*', "");
                cases.push(format!("/a/{empty_star}/b"));
                cases.push(format!("/a/{empty_star}"));
            }
            for case in &cases {
                check(case, state, &[]);
                check(case, state, &[pat.to_string()]);
                check(case, state, &[pat.to_ascii_uppercase()]);
            }
        }

        // Overlapping prefix components (e.g. `.config/.config/gcloud/...`).
        for path in [
            "/home/.config/.config/gcloud/creds",
            "/home/.config/.config/gcloud",
            "/home/.local/.local/share/keyrings/k",
            "/run/run/x",
        ] {
            check(path, state, &[]);
        }

        // 3. State-dir boundaries and paths rejected by config::normal_absolute.
        let s_state = Path::new("/s/state");
        let s_state_mixed = Path::new("/S/State");
        let s_state_unicode = Path::new("/s/St\u{0130}te");
        for path in [
            "/s/state",
            "/s/state/file",
            "/s/state/sub/file",
            "/S/STATE/file",
            "/s/state2",
            "/s/state2/file",
            "/s/stat",
            "/s/state_extra/file",
            "/s/state/.ssh/key",
            "/s/sti\u{0307}te/file",
            "/s/st\u{0130}te/file",
        ] {
            check(path, s_state, &[]);
            check(path, s_state, &[".ssh/".to_string()]);
            check(path, s_state_mixed, &[]);
            check(path, s_state_unicode, &[]);
        }

        for invalid in [
            "",
            "relative/path",
            "secrets.yaml",
            "./a",
            "../a",
            "/a/../b",
            "/a/./b",
            "/a//b",
            "//a/b",
            "/a/b/",
            "/",
            "/.",
            "/..",
        ] {
            check(invalid, s_state, &[]);
        }

        // Multi-wildcard glob_component checks against reference::glob_component.
        let glob_patterns = [
            "", "*", "**", "a", "abc", "*a", "a*", "a*b", "a*b*c", "*a*b*", "a**b",
        ];
        let glob_values = [
            "", "a", "ab", "abc", "axb", "axbxc", "axbyc", "aabbcc", "xaxbx", "aba", "aa",
        ];
        for pat in glob_patterns {
            for val in glob_values {
                assert_eq!(
                    glob_component(pat, val),
                    reference::glob_component(pat, val),
                    "glob_component mismatch for pattern={pat:?} value={val:?}"
                );
            }
        }

        // 4. 2,000 deterministic random paths built from BUILTIN components and filler,
        // each with no lift and one random lift.
        let mut tokens: Vec<String> = vec![
            "home",
            "user",
            "src",
            "docs",
            "projects",
            "run",
            "proc",
            "sys",
            "s",
            "state",
            "state2",
            "config",
            "env",
            "keys",
            "secrets",
            "a",
            "b",
            "file.txt",
            "main.rs",
            "\u{0130}",
            "K",
            "foo.\u{212a}ey",
            ".\u{0130}nv",
        ]
        .into_iter()
        .map(String::from)
        .collect();
        for &pat in BUILTIN {
            for comp in pat.trim_matches('/').split('/') {
                tokens.push(comp.replace('*', ""));
                tokens.push(comp.replace('*', "x"));
                tokens.push(mix_case(&comp.replace('*', "foo")));
            }
        }

        let mut rng: u64 = 0x5eed_cafe_1234_5678;
        let mut next_u64 = || -> u64 {
            rng ^= rng << 13;
            rng ^= rng >> 7;
            rng ^= rng << 17;
            rng
        };

        for _ in 0..2_000 {
            let depth = (next_u64() as usize % 6) + 1;
            let mut path = String::new();
            for _ in 0..depth {
                path.push('/');
                let idx = next_u64() as usize % tokens.len();
                path.push_str(&tokens[idx]);
            }
            if next_u64().is_multiple_of(25) {
                match next_u64() % 3 {
                    0 => path.push('/'),
                    1 => path.push_str("//x"),
                    _ => path.push_str("/.."),
                }
            }
            let lift_pat = BUILTIN[next_u64() as usize % BUILTIN.len()];
            let lift = if next_u64().is_multiple_of(2) {
                lift_pat.to_ascii_uppercase()
            } else {
                lift_pat.to_string()
            };
            check(&path, s_state, &[]);
            check(&path, s_state, &[lift]);
        }
    }

    #[test]
    #[ignore]
    fn denied_is_fast() {
        let state = Path::new("/home/x/.local/state/llm-index");
        let lifts: &[String] = &[];
        let paths: Vec<String> = (0..1000)
            .map(|i| format!("/home/x/projects/workspace/src/module_{i}/handler.rs"))
            .collect();
        let start = std::time::Instant::now();
        let mut hits = 0usize;
        for i in 0..42_000 {
            if std::hint::black_box(denied(
                std::hint::black_box(&paths[i % paths.len()]),
                state,
                lifts,
            )) {
                hits += 1;
            }
        }
        let elapsed = start.elapsed();
        assert_eq!(hits, 0);
        assert!(
            elapsed < std::time::Duration::from_millis(200),
            "42,000 denied() calls took {elapsed:?}, expected < 200ms"
        );
    }
}
