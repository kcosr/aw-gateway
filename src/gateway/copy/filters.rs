//! Explicit exclusions are a union. Keep the normalized matching syntax
//! separate from the original, validated bytes sent to a download guest.
use super::{paths::Plan, send};
use anyhow::{Context, Result, ensure};
use globset::{GlobBuilder, GlobSet, GlobSetBuilder};
use std::ffi::CString;
use std::os::unix::ffi::OsStrExt;

const DOWNLOAD_LIMIT: usize = 4092;
const UPLOAD_LIMIT: usize = 32 * 1024;
const FILE_LIMIT: usize = 64 * 1024;

pub(super) struct Rules {
    any: GlobSet,
    directories: GlobSet,
    pub git: bool,
    pub packet: Vec<u8>,
}

struct Builder {
    any: GlobSetBuilder,
    directories: GlobSetBuilder,
    count: usize,
    program: Vec<u8>,
}

impl Default for Builder {
    fn default() -> Self {
        Self {
            any: GlobSetBuilder::new(),
            directories: GlobSetBuilder::new(),
            count: 0,
            program: Vec::new(),
        }
    }
}

impl Builder {
    fn add(&mut self, pattern: &str, limit: usize) -> Result<()> {
        ensure!(
            self.count < 256 && pattern.len() <= 1024,
            "copy exclusion limit exceeded"
        );
        ensure!(
            self.program.len() + usize::from(self.count > 0) + pattern.len() <= limit,
            "copy exclusions exceed {limit} bytes"
        );
        ensure!(
            !pattern.starts_with('!')
                && !pattern.starts_with("+ ")
                && !pattern.starts_with("- ")
                && !pattern.contains(['[', ']', '\\'])
                && !pattern.chars().any(char::is_control)
                && pattern.matches('*').count() <= 16,
            "unsupported copy exclusion syntax or too many stars"
        );
        let (raw, directory) = match pattern
            .strip_suffix("/***")
            .or_else(|| pattern.strip_suffix('/'))
        {
            Some(raw) => (raw, true),
            None => (pattern, false),
        };
        ensure!(
            !pattern.ends_with("/***") || !raw.ends_with("**"),
            "use /*** after a non-globstar component"
        );
        let anchored = raw.starts_with('/');
        let mut parts = Vec::new();
        let mut stars = 0;
        for (i, part) in raw.strip_prefix('/').unwrap_or(raw).split('/').enumerate() {
            ensure!(
                i < 128 && !matches!(part, "" | "." | ".."),
                "invalid copy exclusion component"
            );
            if part == "**" {
                if parts.last() == Some(&"**") {
                    continue;
                }
                stars += 1;
                ensure!(stars <= 4, "too many globstars in copy exclusion");
            } else {
                ensure!(!part.contains("**"), "use ** as a complete path component");
            }
            parts.push(part);
        }
        if !anchored && parts[0] != "**" {
            parts.insert(0, "**");
        }
        // A terminal globstar consumes at least one component.
        if parts.last() == Some(&"**") {
            parts.push("*");
        }
        let glob = parts.join("/").replace('{', "\\{").replace('}', "\\}");
        let compiled = GlobBuilder::new(&glob)
            .literal_separator(true)
            .backslash_escape(true)
            .build()
            .map_err(|_| anyhow::anyhow!("invalid copy exclusion"))?;
        if directory {
            self.directories.add(compiled);
        } else {
            self.any.add(compiled);
        }
        if self.count != 0 {
            self.program.push(b'\n');
        }
        self.program.extend_from_slice(pattern.as_bytes());
        self.count += 1;
        Ok(())
    }

    fn finish(self, upload: bool, git: bool) -> Result<Rules> {
        let mut packet = Vec::new();
        if !upload {
            packet.extend_from_slice(&(self.program.len() as u32).to_be_bytes());
            packet.extend(self.program);
        }
        let compile = |set: GlobSetBuilder| {
            set.build()
                .map_err(|_| anyhow::anyhow!("copy exclusion program too complex"))
        };
        Ok(Rules {
            any: compile(self.any)?,
            directories: compile(self.directories)?,
            git,
            packet,
        })
    }
}

impl Rules {
    pub(super) fn load(plan: &Plan, patterns: &[String], git: bool) -> Result<Self> {
        let limit = if plan.upload {
            UPLOAD_LIMIT
        } else {
            DOWNLOAD_LIMIT
        };
        let mut builder = Builder::default();
        for (i, pattern) in patterns.iter().enumerate() {
            builder
                .add(pattern, limit)
                .with_context(|| format!("invalid --exclude rule {}", i + 1))?;
        }
        let mut remaining = FILE_LIMIT;
        for (index, path) in plan.rule_files.iter().enumerate() {
            let number = index + 1;
            let name = CString::new(path.as_os_str().as_bytes())?;
            let text = send::control(&name, remaining)
                .with_context(|| format!("read --exclude-from file {number}"))?;
            remaining -= text.len();
            for (i, line) in text
                .strip_prefix('\u{feff}')
                .unwrap_or(&text)
                .lines()
                .enumerate()
            {
                if !line.is_empty() && !line.starts_with(['#', ';']) {
                    builder.add(line, limit).with_context(|| {
                        format!("invalid --exclude-from file {number} line {}", i + 1)
                    })?;
                }
            }
        }
        builder.finish(plan.upload, git)
    }

    pub(super) fn excludes(&self, path: &str) -> bool {
        self.any.is_match(path)
    }

    pub(super) fn excludes_directory(&self, path: &str) -> bool {
        self.directories.is_match(path)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rules(pattern: &str) -> Result<Rules> {
        let mut b = Builder::default();
        b.add(pattern, DOWNLOAD_LIMIT)?;
        b.finish(false, false)
    }

    #[test]
    fn anchored_paths_and_byte_globs() -> Result<()> {
        for (rule, path, matched) in [
            ("?", "工", false),
            ("???", "d/工", true),
            ("a/??", "a/工具", false),
            ("a/??????", "a/工具", true),
            ("*.log", ".log", true),
            ("a/*", "a/b/c", false),
            ("{x,y}", "a/{x,y}", true),
            ("{x,y}", "x", false),
            ("*x*", "[x]", true),
            ("a/b", "sub/a/b", true),
            ("/a/b", "sub/a/b", false),
            ("**/foo", "foo", true),
            ("/**/foo", "foo", true),
            ("a/**/b", "a/b", true),
            ("a/**/**", "a", false),
            ("a/**/**", "a/b", true),
            ("/**", "d", true),
            ("a/**/b", "x/a/c/d/b", true),
            ("a/**/b", "xa/c/b", false),
        ] {
            assert_eq!(rules(rule)?.excludes(path), matched, "{rule} {path}");
        }
        for rule in ["cache/", "cache/***", "**/"] {
            let r = rules(rule)?;
            assert!(r.excludes_directory("sub/cache"));
            assert!(!r.excludes("sub/cache"));
        }
        assert!(!rules("a/**/")?.excludes_directory("a"));
        assert!(rules("a/**/")?.excludes_directory("a/b"));
        Ok(())
    }

    #[test]
    fn syntax_and_packet_limits() -> Result<()> {
        for bad in [
            "",
            "/",
            ".",
            "..",
            "a//b",
            "//a",
            "a/../b",
            "a/./b",
            "a\nb",
            "a\\b",
            "a[b",
            "b]",
            "!x",
            "+ x",
            "- x",
            "a**",
            "a/***/",
            "***",
            "/***",
            "**/a/**/b/**/c/**/d/**",
        ] {
            assert!(rules(bad).is_err(), "{bad}");
        }
        assert!(rules(&"x/".repeat(128)).is_ok());
        assert!(rules(&"x/".repeat(129)).is_err());
        assert!(rules(&format!("{}/***", "a*".repeat(13))).is_ok());
        assert!(rules(&format!("{}/***", "a*".repeat(14))).is_err());
        assert!(rules(&"a".repeat(1025)).is_err());
        let mut b = Builder::default();
        for _ in 0..3 {
            b.add(&"a".repeat(1024), DOWNLOAD_LIMIT)?;
        }
        b.add(&"a".repeat(1017), DOWNLOAD_LIMIT)?;
        assert!(b.add("x", DOWNLOAD_LIMIT).is_err());
        assert_eq!(b.finish(false, false)?.packet.len(), 4096);
        let mut b = Builder::default();
        for _ in 0..256 {
            b.add("x", UPLOAD_LIMIT)?;
        }
        assert!(b.add("x", UPLOAD_LIMIT).is_err());
        Ok(())
    }
}
