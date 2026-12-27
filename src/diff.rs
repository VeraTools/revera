use std::collections::BTreeSet;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DiffLineKind {
    Add,
    Del,
    Ctx,
}

#[derive(Debug, Clone)]
pub struct DiffLine {
    pub kind: DiffLineKind,
    pub old_no: Option<u32>,
    pub new_no: Option<u32>,
    pub text: String,
}

#[derive(Debug, Clone)]
pub struct Hunk {
    pub old_start: u32,
    pub old_len: u32,
    pub new_start: u32,
    pub new_len: u32,
    pub lines: Vec<DiffLine>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FileStatus {
    Added,
    Modified,
    Deleted,
    Renamed,
}

#[derive(Debug, Clone)]
pub struct FileDiff {
    pub old_path: String,
    pub new_path: String,
    pub status: FileStatus,
    pub hunks: Vec<Hunk>,
    /// Kind of change the diff names without showing its content.
    pub opaque: Option<&'static str>,
}

#[derive(Debug, Clone, Default)]
pub struct DiffSet {
    pub files: Vec<FileDiff>,
}

impl DiffSet {
    pub fn file(&self, path: &str) -> Option<&FileDiff> {
        self.files
            .iter()
            .find(|f| f.new_path == path)
            .or_else(|| self.files.iter().find(|f| f.old_path == path))
    }

    pub fn head_side_lines(&self, path: &str) -> BTreeSet<u32> {
        let mut out = BTreeSet::new();
        if let Some(f) = self.file(path) {
            for h in &f.hunks {
                for l in &h.lines {
                    if matches!(l.kind, DiffLineKind::Add | DiffLineKind::Ctx)
                        && let Some(n) = l.new_no
                    {
                        out.insert(n);
                    }
                }
            }
        }
        out
    }

    /// Hunk containing head-side line `line`, rendered with +/-/space prefixes.
    pub fn hunk_containing(&self, path: &str, line: u32) -> Option<String> {
        self.hunk_containing_bounded(path, line, None)
    }

    /// The line number a citation uses: the head side, or the old side in a
    /// deleted file, which has no other.
    fn cited_no(f: &FileDiff, l: &DiffLine) -> Option<u32> {
        match l.kind {
            DiffLineKind::Del if f.status == FileStatus::Deleted => l.old_no,
            DiffLineKind::Del => None,
            _ => l.new_no,
        }
    }

    fn hunk_containing_bounded(
        &self,
        path: &str,
        line: u32,
        max_bytes: Option<usize>,
    ) -> Option<String> {
        let f = self.file(path)?;
        for h in &f.hunks {
            let in_range = h.lines.iter().any(|l| Self::cited_no(f, l) == Some(line));
            if in_range {
                return Some(Self::render_hunk_around(f, h, Some(line), max_bytes));
            }
        }
        None
    }

    /// Exact diff context, or the nearest head-side hunk within 40 lines.
    pub fn diff_context(&self, path: &str, line: u32) -> Result<String, String> {
        self.diff_context_bounded(path, line, usize::MAX)
    }

    /// Exact diff context bounded to `max_bytes` (including header, notices and
    /// omission markers), keeping the requested `line` centered in the rendered
    /// window so outer tool truncation cannot drop it. An overlong requested
    /// line is shortened rather than dropped when the header and markers fit.
    pub fn diff_context_bounded(
        &self,
        path: &str,
        line: u32,
        max_bytes: usize,
    ) -> Result<String, String> {
        let cap = (max_bytes < usize::MAX).then_some(max_bytes);
        if let Some(context) = self.hunk_containing_bounded(path, line, cap) {
            return Ok(context);
        }
        let f = self
            .file(path)
            .ok_or_else(|| format!("{path} is not changed in this pull request; use read_file"))?;
        let nearest = f.hunks.iter().min_by_key(|h| {
            let end = h.new_start.saturating_add(h.new_len.saturating_sub(1));
            h.new_start
                .saturating_sub(line)
                .max(line.saturating_sub(end))
        });
        if let Some(h) = nearest {
            let end = h.new_start.saturating_add(h.new_len.saturating_sub(1));
            let distance = h
                .new_start
                .saturating_sub(line)
                .max(line.saturating_sub(end));
            if distance <= 40 {
                let prefix = format!(
                    "Requested line {path}:{line} is outside the diff; showing head-side range {}.\n",
                    Self::head_range(h)
                );
                let inner_cap = cap.map(|b| b.saturating_sub(prefix.len()));
                let rendered = format!(
                    "{prefix}{}",
                    Self::render_hunk_around(f, h, Some(line), inner_cap)
                );
                return Ok(truncate_string(rendered, max_bytes));
            }
        }
        let ranges = f
            .hunks
            .iter()
            .take(20)
            .map(Self::head_range)
            .collect::<Vec<_>>();
        let ranges = if ranges.is_empty() {
            "none".into()
        } else {
            ranges.join(", ")
        };
        let more = if f.hunks.len() > 20 { ", …" } else { "" };
        Err(truncate_string(
            format!(
                "no hunk within 40 lines of {path}:{line}; head-side hunk ranges: {ranges}{more}"
            ),
            max_bytes,
        ))
    }

    fn head_range(h: &Hunk) -> String {
        if h.new_len == 0 {
            // A deletion-only hunk has an anchor, not a head-side line range.
            format!("+{},0 (empty)", h.new_start)
        } else {
            format!(
                "+{}..{}",
                h.new_start,
                h.new_start.saturating_add(h.new_len - 1)
            )
        }
    }

    fn format_hunk_line(l: &DiffLine) -> String {
        let (pfx, nums) = match l.kind {
            DiffLineKind::Add => ('+', format!("    ->{}", l.new_no.unwrap_or(0))),
            DiffLineKind::Del => ('-', format!("{}->    ", l.old_no.unwrap_or(0))),
            DiffLineKind::Ctx => (
                ' ',
                format!("{}:{}", l.old_no.unwrap_or(0), l.new_no.unwrap_or(0)),
            ),
        };
        format!("{} {:>12} {}\n", pfx, nums, l.text)
    }

    /// Byte length of `format_hunk_line(l)` without allocating it.
    fn hunk_line_len(l: &DiffLine) -> usize {
        fn digits(n: u32) -> usize {
            n.checked_ilog10().map_or(1, |d| d as usize + 1)
        }
        let nums = match l.kind {
            DiffLineKind::Add => 6 + digits(l.new_no.unwrap_or(0)),
            DiffLineKind::Del => digits(l.old_no.unwrap_or(0)) + 6,
            DiffLineKind::Ctx => digits(l.old_no.unwrap_or(0)) + 1 + digits(l.new_no.unwrap_or(0)),
        };
        // "{pfx} {nums:>12} {text}\n"
        3 + nums.max(12) + l.text.len() + 1
    }

    /// `format_hunk_line(l)` shortened to at most `max_len` bytes by cutting
    /// the text and marking the cut, or `None` when even the line prefix
    /// cannot fit.
    fn format_hunk_line_within(l: &DiffLine, max_len: usize) -> Option<String> {
        const CUT: &str = "…";
        let full = Self::hunk_line_len(l);
        if full <= max_len {
            return Some(Self::format_hunk_line(l));
        }
        let overhead = full - l.text.len() + CUT.len();
        let room = max_len.checked_sub(overhead)?;
        let text = truncate_str(&l.text, room);
        let mut line = Self::format_hunk_line(&DiffLine {
            kind: l.kind,
            old_no: l.old_no,
            new_no: l.new_no,
            text: String::new(),
        });
        line.pop();
        line.push_str(text);
        line.push_str(CUT);
        line.push('\n');
        Some(line)
    }

    fn omitted_marker(count: usize, side: &str) -> String {
        format!("...[{count} {side} hunk lines omitted]\n")
    }

    fn render_hunk_around(
        f: &FileDiff,
        h: &Hunk,
        target: Option<u32>,
        max_bytes: Option<usize>,
    ) -> String {
        const MAX_HUNK_LINES: usize = 200;
        const WINDOW_HALF: usize = 80;
        let header = format!(
            "@@ -{},{} +{},{} @@ {}\n",
            h.old_start, h.old_len, h.new_start, h.new_len, f.new_path
        );
        let total_bytes = h.lines.iter().fold(header.len(), |acc, l| {
            acc.saturating_add(Self::hunk_line_len(l))
        });
        let needs_window =
            h.lines.len() > MAX_HUNK_LINES || max_bytes.is_some_and(|cap| total_bytes > cap);
        let mut center = None;
        let (start, end) = if needs_window
            && let Some(line) = target
            && !h.lines.is_empty()
        {
            let c = h
                .lines
                .iter()
                .position(|l| Self::cited_no(f, l) == Some(line))
                .unwrap_or_else(|| {
                    h.lines
                        .iter()
                        .enumerate()
                        .min_by_key(|(_, l)| {
                            Self::cited_no(f, l).map_or(u32::MAX, |n| n.abs_diff(line))
                        })
                        .map_or(0, |(i, _)| i)
                });
            center = Some(c);
            let min_start = c.saturating_sub(WINDOW_HALF);
            let max_end = (c + WINDOW_HALF + 1).min(h.lines.len());
            if let Some(cap) = max_bytes {
                // Reserve the widest possible omission markers so the final
                // window plus markers stays within `cap`.
                let reserve = Self::omitted_marker(h.lines.len(), "earlier").len()
                    + Self::omitted_marker(h.lines.len(), "later").len();
                let mut start = c;
                let mut end = c + 1;
                let mut used = header.len() + reserve + Self::hunk_line_len(&h.lines[c]);
                loop {
                    let mut grew = false;
                    if start > min_start {
                        let cost = Self::hunk_line_len(&h.lines[start - 1]);
                        if used.saturating_add(cost) <= cap {
                            start -= 1;
                            used += cost;
                            grew = true;
                        }
                    }
                    if end < max_end {
                        let cost = Self::hunk_line_len(&h.lines[end]);
                        if used.saturating_add(cost) <= cap {
                            end += 1;
                            used += cost;
                            grew = true;
                        }
                    }
                    if !grew {
                        break;
                    }
                }
                (start, end)
            } else {
                (min_start, max_end)
            }
        } else {
            (0, h.lines.len())
        };
        let before = (start > 0).then(|| Self::omitted_marker(start, "earlier"));
        let after =
            (end < h.lines.len()).then(|| Self::omitted_marker(h.lines.len() - end, "later"));
        let mut s = header;
        if let Some(m) = &before {
            s.push_str(m);
        }
        let fixed = s.len() + after.as_ref().map_or(0, String::len);
        match (max_bytes, center) {
            // The requested line alone overflows: shorten its text rather than
            // dropping it, keeping the header and omission markers intact.
            (Some(cap), Some(c))
                if end - start == 1
                    && fixed.saturating_add(Self::hunk_line_len(&h.lines[c])) > cap =>
            {
                if let Some(line) = cap
                    .checked_sub(fixed)
                    .and_then(|room| Self::format_hunk_line_within(&h.lines[c], room))
                {
                    s.push_str(&line);
                }
            }
            _ => {
                for l in &h.lines[start..end] {
                    s.push_str(&Self::format_hunk_line(l));
                }
            }
        }
        if let Some(m) = &after {
            s.push_str(m);
        }
        match max_bytes {
            Some(cap) => truncate_string(s, cap),
            None => s,
        }
    }

    pub fn render(&self) -> String {
        self.files.iter().map(Self::render_file).collect()
    }

    /// Files whose diff `render_truncated(max_bytes)` omits.
    pub fn omitted_files(&self, max_bytes: usize) -> Vec<String> {
        self.files
            .iter()
            .zip(self.selected_files(max_bytes))
            .filter(|(_, selected)| !selected)
            .map(|(f, _)| f.new_path.clone())
            .collect()
    }

    /// Coverage notes for files whose diff has no reviewable content.
    pub fn opaque_changes(&self) -> Vec<String> {
        const LISTED: usize = 20;
        let mut notes: Vec<String> = self
            .files
            .iter()
            .filter(|f| f.hunks.is_empty())
            .filter_map(|f| {
                let path = crate::report::public_code_span(&f.new_path);
                Some(format!("{path} {}", f.opaque?))
            })
            .collect();
        if notes.len() > LISTED {
            let more = notes.split_off(LISTED).len();
            notes.push(format!("{more} more binary or file mode change(s)"));
        }
        notes
    }

    const SMALL_OMIT_LIMIT: usize = 20;
    const TRAILER_RESERVE: usize = 112;

    fn select_within(&self, max_bytes: usize) -> Vec<bool> {
        let mut order: Vec<_> = (0..self.files.len()).collect();
        order.sort_by_key(|&i| {
            let f = &self.files[i];
            let priority = file_priority(&f.new_path);
            let low_signal = priority == LOW_SIGNAL_PRIORITY;
            (low_signal, f.status == FileStatus::Deleted, priority)
        });
        let mut selected = vec![false; self.files.len()];
        let mut used = 0usize;
        for i in order {
            let f = &self.files[i];
            let bytes = Self::render_file_len(f);
            if used.saturating_add(bytes) <= max_bytes {
                selected[i] = true;
                used += bytes;
            } else {
                used = used.saturating_add(Self::omitted_note_len(f));
            }
        }
        selected
    }

    fn selected_files(&self, max_bytes: usize) -> Vec<bool> {
        let selected = self.select_within(max_bytes);
        let omitted_total = selected.iter().filter(|&&keep| !keep).count();
        if omitted_total > Self::SMALL_OMIT_LIMIT && max_bytes >= Self::TRAILER_RESERVE {
            let selected_bytes: usize = self
                .files
                .iter()
                .zip(&selected)
                .filter(|(_, keep)| **keep)
                .map(|(f, _)| Self::render_file_len(f))
                .sum();
            if selected_bytes.saturating_add(Self::TRAILER_RESERVE) > max_bytes {
                return self.select_within(max_bytes - Self::TRAILER_RESERVE);
            }
        }
        selected
    }

    fn omitted_note_len(f: &FileDiff) -> usize {
        "diff --git a/".len()
            + f.old_path.len()
            + " b/".len()
            + f.new_path.len()
            + "\n[file diff omitted: exceeds max_diff_bytes; hunks still available through diff_context]\n"
                .len()
    }

    fn omitted_note(f: &FileDiff) -> String {
        format!(
            "diff --git a/{} b/{}\n[file diff omitted: exceeds max_diff_bytes; hunks still available through diff_context]\n",
            f.old_path, f.new_path
        )
    }

    /// Render truncated to `max_bytes` (per-file note when a file doesn't fit,
    /// collapsing excess omission notices into a single summary when many files
    /// are omitted so the rendered diff stays bounded).
    pub fn render_truncated(&self, max_bytes: usize) -> String {
        let selected = self.selected_files(max_bytes);
        let selected_bytes: usize = self
            .files
            .iter()
            .zip(&selected)
            .filter(|(_, keep)| **keep)
            .map(|(f, _)| Self::render_file_len(f))
            .sum();
        let omitted_total = selected.iter().filter(|&&keep| !keep).count();
        let mut s = String::with_capacity(selected_bytes.min(max_bytes));
        let mut extra_omitted = 0usize;
        let mut notice_budget = max_bytes.saturating_sub(selected_bytes);
        // Preserve per-file omission notes for small PRs; on very wide PRs,
        // bound omission notices and the summary trailer strictly within max_bytes.
        for (f, keep) in self.files.iter().zip(selected) {
            if keep {
                s.push_str(&Self::render_file(f));
            } else {
                let note = Self::omitted_note(f);
                if extra_omitted == 0
                    && note.len() <= notice_budget
                    && (omitted_total <= Self::SMALL_OMIT_LIMIT
                        || notice_budget - note.len() >= Self::TRAILER_RESERVE)
                {
                    s.push_str(&note);
                    notice_budget -= note.len();
                } else {
                    extra_omitted += 1;
                }
            }
        }
        if extra_omitted > 0 {
            let trailer = format!(
                "...[{extra_omitted} more file(s) omitted: exceeds max_diff_bytes; use diff_context or read_file]\n"
            );
            if trailer.len() <= notice_budget {
                s.push_str(&trailer);
            }
        }
        s
    }

    fn decimal_len(mut n: u32) -> usize {
        if n == 0 {
            return 1;
        }
        let mut d = 0;
        while n > 0 {
            d += 1;
            n /= 10;
        }
        d
    }

    fn render_file_len(f: &FileDiff) -> usize {
        let mut total =
            "diff --git a/".len() + f.old_path.len() + " b/".len() + f.new_path.len() + 1;
        for h in &f.hunks {
            total += 4
                + Self::decimal_len(h.old_start)
                + 1
                + Self::decimal_len(h.old_len)
                + 2
                + Self::decimal_len(h.new_start)
                + 1
                + Self::decimal_len(h.new_len)
                + 4;
            for l in &h.lines {
                total += 1 + l.text.len() + 1;
            }
        }
        total
    }

    fn render_file(f: &FileDiff) -> String {
        let mut part = format!("diff --git a/{} b/{}\n", f.old_path, f.new_path);
        for h in &f.hunks {
            part.push_str(&format!(
                "@@ -{},{} +{},{} @@\n",
                h.old_start, h.old_len, h.new_start, h.new_len
            ));
            for l in &h.lines {
                let p = match l.kind {
                    DiffLineKind::Add => '+',
                    DiffLineKind::Del => '-',
                    DiffLineKind::Ctx => ' ',
                };
                part.push(p);
                part.push_str(&l.text);
                part.push('\n');
            }
        }
        part
    }

    /// Per-file excerpt used for validator context.
    pub fn file_excerpt(&self, path: &str) -> String {
        self.files
            .iter()
            .filter(|f| f.new_path == path || f.old_path == path)
            .map(Self::render_file)
            .collect()
    }

    /// Bounded stand-in for a `file_excerpt` too large to send: the hunks
    /// around `lines` (head side), each with an equal share of `max_bytes`.
    pub fn excerpt_around(&self, path: &str, lines: &[u32], max_bytes: usize) -> String {
        const NOTE: &str = "[file diff too large to show whole; only the hunks around the cited lines follow, others are available through diff_context]\n";
        let count = lines.len().max(1);
        let share = max_bytes.saturating_sub(NOTE.len() + count) / count;
        let mut parts: Vec<String> = vec![];
        for &line in lines {
            let part = self
                .diff_context_bounded(path, line, share)
                .unwrap_or_else(|e| e);
            if !parts.contains(&part) {
                parts.push(part);
            }
        }
        truncate_string(format!("{NOTE}{}", parts.join("\n")), max_bytes)
    }
}

const LOW_SIGNAL_PRIORITY: u8 = 4;

/// Budget priority: source, tests, build/config, prose/guidance, then low-signal artifacts.
fn file_priority(path: &str) -> u8 {
    let path = path.to_ascii_lowercase();
    let parts: Vec<_> = path.split('/').collect();
    let name = parts.last().copied().unwrap_or("");
    let extension = name.rsplit_once('.').map_or("", |(_, ext)| ext);
    if matches!(extension, "lock" | "lockb")
        || matches!(
            name,
            "package-lock.json" | "npm-shrinkwrap.json" | "pnpm-lock.yaml" | "yarn.lock" | "go.sum"
        )
        || parts.iter().any(|part| {
            matches!(
                *part,
                "vendor"
                    | "vendors"
                    | "vendored"
                    | "third_party"
                    | "third-party"
                    | "node_modules"
                    | "generated"
                    | "__generated__"
                    | "gen"
                    | "dist"
            )
        })
        || name.contains(".min.")
        || name.contains(".generated.")
        || name.contains(".g.")
        || name.contains(".pb.")
        || name.ends_with("_pb2.py")
        || name.ends_with("_pb2_grpc.py")
    {
        return LOW_SIGNAL_PRIORITY;
    }
    let build_config = matches!(
        extension,
        "toml"
            | "yaml"
            | "yml"
            | "json"
            | "jsonc"
            | "json5"
            | "ini"
            | "cfg"
            | "conf"
            | "config"
            | "xml"
            | "gradle"
            | "cmake"
    ) || parts.contains(&".github")
        || matches!(
            name,
            "makefile"
                | "gnumakefile"
                | "cmakelists.txt"
                | "build.rs"
                | "build"
                | "build.bazel"
                | "workspace"
                | "workspace.bazel"
                | "dockerfile"
                | "containerfile"
                | "justfile"
                | "gemfile"
                | "rakefile"
                | "setup.py"
                | ".gitignore"
                | ".gitattributes"
                | ".dockerignore"
                | ".editorconfig"
                | ".tool-versions"
        )
        || name.starts_with("dockerfile.");
    let source = matches!(
        extension,
        "rs" | "c"
            | "h"
            | "cc"
            | "cpp"
            | "cxx"
            | "hpp"
            | "hxx"
            | "cs"
            | "fs"
            | "fsx"
            | "go"
            | "java"
            | "kt"
            | "kts"
            | "scala"
            | "swift"
            | "m"
            | "mm"
            | "py"
            | "pyi"
            | "rb"
            | "php"
            | "pl"
            | "pm"
            | "lua"
            | "js"
            | "jsx"
            | "ts"
            | "tsx"
            | "mjs"
            | "cjs"
            | "mts"
            | "cts"
            | "vue"
            | "svelte"
            | "html"
            | "htm"
            | "css"
            | "scss"
            | "sass"
            | "less"
            | "sh"
            | "bash"
            | "zsh"
            | "fish"
            | "ps1"
            | "r"
            | "jl"
            | "ex"
            | "exs"
            | "erl"
            | "hrl"
            | "hs"
            | "lhs"
            | "clj"
            | "cljs"
            | "cljc"
            | "dart"
            | "sql"
            | "graphql"
            | "gql"
            | "proto"
            | "zig"
            | "ml"
            | "mli"
            | "nim"
    );
    if (matches!(
        extension,
        "md" | "markdown" | "mdx" | "rst" | "txt" | "adoc" | "asciidoc"
    ) && name != "cmakelists.txt")
        || matches!(
            name,
            "readme" | "license" | "copying" | "changelog" | "contributing" | "authors" | "notice"
        )
        || (!source
            && !build_config
            && parts.iter().any(|part| {
                matches!(
                    *part,
                    "doc"
                        | "docs"
                        | "documentation"
                        | "skill"
                        | "skills"
                        | "rule"
                        | "rules"
                        | ".agents"
                        | ".claude"
                        | ".opencode"
                        | ".cursor"
                )
            }))
    {
        return 3;
    }
    if parts.iter().any(|part| {
        matches!(
            *part,
            "test" | "tests" | "__tests__" | "spec" | "specs" | "fixtures" | "testdata"
        )
    }) || name.starts_with("test_")
        || name.contains(".test.")
        || name.contains(".spec.")
        || name
            .rsplit_once('.')
            .is_some_and(|(stem, _)| stem.ends_with("_test") || stem.ends_with("_tests"))
    {
        return 1;
    }
    if build_config {
        return 2;
    }
    0
}

fn parse_hunk_header(line: &str) -> Option<(u32, u32, u32, u32)> {
    // @@ -a[,b] +c[,d] @@
    let line = line.trim_start_matches("@@");
    let mut it = line.split_whitespace();
    let old = it.next()?.strip_prefix('-')?;
    let new = it.next()?.strip_prefix('+')?;
    let (os, ol) = split_range(old);
    let (ns, nl) = split_range(new);
    Some((os, ol, ns, nl))
}

fn split_range(s: &str) -> (u32, u32) {
    match s.split_once(',') {
        Some((a, b)) => (a.parse().unwrap_or(0), b.parse().unwrap_or(0)),
        None => (s.parse().unwrap_or(0), 1),
    }
}

fn strip_ab_prefix(path: &str) -> String {
    if let Some(p) = path.strip_prefix("a/").or_else(|| path.strip_prefix("b/")) {
        p.to_string()
    } else {
        path.to_string()
    }
}

/// Unquote a git C-style quoted path (`"a\tb"` → `a<TAB>b`, `\ooo` octal
/// escapes decoded to bytes then UTF-8).
fn unquote(s: &str) -> Option<String> {
    let s = s.trim();
    let inner = s.strip_prefix('"')?.strip_suffix('"')?;
    let b = inner.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'\\' && i + 1 < b.len() {
            i += 1;
            match b[i] {
                b'"' => out.push(b'"'),
                b'\\' => out.push(b'\\'),
                b't' => out.push(b'\t'),
                b'n' => out.push(b'\n'),
                b'r' => out.push(b'\r'),
                c @ b'0'..=b'7' => {
                    let mut v = (c - b'0') as u16;
                    let mut n = 1;
                    while n < 3 && i + 1 < b.len() && (b'0'..=b'7').contains(&b[i + 1]) {
                        i += 1;
                        v = v * 8 + (b[i] - b'0') as u16;
                        n += 1;
                    }
                    out.push(v as u8);
                }
                c => out.push(c),
            }
            i += 1;
        } else {
            out.push(b[i]);
            i += 1;
        }
    }
    Some(String::from_utf8_lossy(&out).into_owned())
}

/// Next path token from a diff header line; handles quoted paths containing
/// spaces. Returns (decoded path, remainder).
fn path_token(s: &str) -> (String, &str) {
    let s = s.trim_start();
    if s.starts_with('"') {
        let b = s.as_bytes();
        let mut i = 1;
        while i < b.len() {
            match b[i] {
                b'\\' => i += 2,
                b'"' => {
                    let tok = &s[..=i];
                    return (unquote(tok).unwrap_or_else(|| tok.to_string()), &s[i + 1..]);
                }
                _ => i += 1,
            }
        }
        (unquote(s).unwrap_or_else(|| s.to_string()), "")
    } else {
        match s.find(char::is_whitespace) {
            Some(i) => (s[..i].to_string(), &s[i..]),
            None => (s.to_string(), ""),
        }
    }
}

/// Old and new paths of a `diff --git` header. Git leaves spaces unquoted, so
/// the split is only certain when both names are equal; a rename is corrected
/// by its own `rename from`/`rename to` lines.
fn header_paths(rest: &str) -> (String, String) {
    let mid = rest.len() / 2;
    if let (Some(a), Some(b)) = (rest.get(..mid), rest.get(mid..))
        && let (Some(a), Some(b)) = (a.strip_prefix("a/"), b.strip_prefix(" b/"))
        && a == b
    {
        return (a.to_string(), b.to_string());
    }
    let (a, rest) = path_token(rest);
    let (b, _) = path_token(rest);
    (strip_ab_prefix(&a), strip_ab_prefix(&b))
}

/// Unquote (if quoted) then strip a/ or b/ prefix.
fn normalize_diff_path(path: &str) -> String {
    let p = path.trim();
    let p = if p.starts_with('"') {
        unquote(p).unwrap_or_else(|| p.to_string())
    } else {
        p.to_string()
    };
    strip_ab_prefix(&p)
}

/// Parse `git diff` unified output (handles `diff --git`, rename headers,
/// new/deleted files, `\ No newline at end of file`).
pub fn parse_unified(text: &str) -> DiffSet {
    let mut set = DiffSet::default();
    let mut cur: Option<FileDiff> = None;
    let mut hunk: Option<Hunk> = None;
    let mut old_no = 0u32;
    let mut new_no = 0u32;
    let mut rem_old = 0u32;
    let mut rem_new = 0u32;

    for raw in text.lines() {
        let line = raw.strip_suffix('\r').unwrap_or(raw);
        let in_hunk_body = hunk.is_some() && (rem_old > 0 || rem_new > 0);
        if !in_hunk_body && let Some(rest) = line.strip_prefix("diff --git ") {
            if let Some(mut f) = cur.take() {
                if let Some(h) = hunk.take() {
                    f.hunks.push(h);
                }
                set.files.push(f);
            }
            let (a, b) = header_paths(rest);
            cur = Some(FileDiff {
                old_path: a,
                new_path: b,
                status: FileStatus::Modified,
                hunks: vec![],
                opaque: None,
            });
            rem_old = 0;
            rem_new = 0;
            continue;
        }
        let Some(f) = cur.as_mut() else { continue };
        if in_hunk_body {
            if let Some(h) = hunk.as_mut() {
                if line.starts_with('\\') {
                    // "\ No newline at end of file" — annotate previous line, skip.
                    continue;
                }
                let (kind, text) = match line.as_bytes().first() {
                    Some(b'+') => (DiffLineKind::Add, &line[1..]),
                    Some(b'-') => (DiffLineKind::Del, &line[1..]),
                    _ => (DiffLineKind::Ctx, line.strip_prefix(' ').unwrap_or(line)),
                };
                let (o, n) = match kind {
                    DiffLineKind::Add => {
                        let r = (None, Some(new_no));
                        new_no += 1;
                        rem_new = rem_new.saturating_sub(1);
                        r
                    }
                    DiffLineKind::Del => {
                        let r = (Some(old_no), None);
                        old_no += 1;
                        rem_old = rem_old.saturating_sub(1);
                        r
                    }
                    DiffLineKind::Ctx => {
                        let r = (Some(old_no), Some(new_no));
                        old_no += 1;
                        new_no += 1;
                        rem_old = rem_old.saturating_sub(1);
                        rem_new = rem_new.saturating_sub(1);
                        r
                    }
                };
                h.lines.push(DiffLine {
                    kind,
                    old_no: o,
                    new_no: n,
                    text: text.to_string(),
                });
            }
            continue;
        }
        if line.starts_with('\\') && hunk.is_some() {
            continue;
        }
        if let Some(p) = line.strip_prefix("rename from ") {
            f.old_path = normalize_diff_path(p);
            continue;
        }
        if let Some(p) = line.strip_prefix("rename to ") {
            f.new_path = normalize_diff_path(p);
            f.status = FileStatus::Renamed;
            continue;
        }
        if line.starts_with("new file mode") {
            f.status = FileStatus::Added;
            continue;
        }
        if line.starts_with("new mode ") {
            f.opaque = Some("file mode change");
            continue;
        }
        if line.starts_with("Binary files ") {
            f.opaque = Some("binary change");
            continue;
        }
        if line.starts_with("deleted file mode") {
            f.status = FileStatus::Deleted;
            continue;
        }
        if line.starts_with("--- ") {
            let p = line.trim_start_matches('-').trim();
            if p != "/dev/null" {
                f.old_path = normalize_diff_path(p);
            } else {
                f.status = FileStatus::Added;
            }
            continue;
        }
        if line.starts_with("+++ ") {
            let p = line.trim_start_matches('+').trim();
            if p != "/dev/null" {
                f.new_path = normalize_diff_path(p);
            } else {
                f.status = FileStatus::Deleted;
            }
            continue;
        }
        if line.starts_with("@@") {
            if let Some((os, ol, ns, nl)) = parse_hunk_header(line) {
                if let Some(h) = hunk.take() {
                    f.hunks.push(h);
                }
                old_no = os;
                new_no = ns;
                rem_old = ol;
                rem_new = nl;
                hunk = Some(Hunk {
                    old_start: os,
                    old_len: ol,
                    new_start: ns,
                    new_len: nl,
                    lines: vec![],
                });
            }
            continue;
        }
    }
    if let Some(f) = cur.take() {
        if let Some(h) = hunk.take() {
            let mut f = f;
            f.hunks.push(h);
            set.files.push(f);
            return set;
        }
        set.files.push(f);
    }
    set
}

/// Longest prefix of `s` that is at most `max` bytes and ends on a char boundary.
fn truncate_str(s: &str, max: usize) -> &str {
    if s.len() <= max {
        return s;
    }
    let mut i = max;
    while !s.is_char_boundary(i) {
        i -= 1;
    }
    &s[..i]
}

fn truncate_string(mut s: String, max: usize) -> String {
    let keep = truncate_str(&s, max).len();
    s.truncate(keep);
    s
}

#[cfg(test)]
mod tests {
    use super::file_priority;

    #[test]
    fn diff_file_priority_classifies_common_paths() {
        for (priority, paths) in [
            (
                0,
                vec![
                    "src/main.rs",
                    "app/page.tsx",
                    "lib/module.py",
                    "scripts/run.sh",
                    "src/rules/engine.rs",
                    "docs/src/App.tsx",
                    "docs/example.rs",
                    ".agents/skills/tool/run.py",
                    ".opencode/rules/rule.ts",
                    "skills/review/script.sh",
                ],
            ),
            (
                1,
                vec![
                    "tests/api.rs",
                    "src/parser_tests.rs",
                    "pkg/api_test.go",
                    "src/page.spec.ts",
                    "test_api.py",
                    "__tests__/app.ts",
                ],
            ),
            (
                2,
                vec![
                    "Cargo.toml",
                    "package.json",
                    ".github/workflows/ci.yml",
                    "Dockerfile",
                    "build.rs",
                    "CMakeLists.txt",
                    ".gitignore",
                    "docs/Cargo.toml",
                    "docs/CMakeLists.txt",
                    "docs/Dockerfile",
                    ".claude/settings.json",
                ],
            ),
            (
                3,
                vec![
                    "README.md",
                    "guide.rst",
                    "notes.txt",
                    "guide.adoc",
                    ".cursor/rules/rule.mdc",
                    ".claude/skills/x/SKILL.md",
                    "docs/guide.md",
                ],
            ),
            (
                4,
                vec![
                    "Cargo.lock",
                    "package-lock.json",
                    "pnpm-lock.yaml",
                    "go.sum",
                    "vendor/src/lib.rs",
                    "third_party/tests/api.rs",
                    "app.min.js",
                    "docs/generated/api.md",
                    "src/model.generated.rs",
                    "src/api.pb.go",
                ],
            ),
        ] {
            for path in paths {
                assert_eq!(file_priority(path), priority, "{path}");
            }
        }
    }
}
