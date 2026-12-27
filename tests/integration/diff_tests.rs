use revera::diff::{DiffLineKind, FileStatus, parse_unified};

const BASIC: &str = "\
diff --git a/src/a.rs b/src/a.rs
index 111..222 100644
--- a/src/a.rs
+++ b/src/a.rs
@@ -1,3 +1,4 @@ fn f()
 fn a() {}
-old
+new
+newer
 ctx
";

#[test]
fn parses_basic_hunk() {
    let d = parse_unified(BASIC);
    assert_eq!(d.files.len(), 1);
    let f = &d.files[0];
    assert_eq!(f.new_path, "src/a.rs");
    assert_eq!(f.status, FileStatus::Modified);
    let h = &f.hunks[0];
    assert_eq!(
        (h.old_start, h.old_len, h.new_start, h.new_len),
        (1, 3, 1, 4)
    );
    // kinds and line numbers
    assert_eq!(h.lines[0].kind, DiffLineKind::Ctx);
    assert_eq!(h.lines[1].kind, DiffLineKind::Del);
    assert_eq!(h.lines[1].old_no, Some(2));
    assert_eq!(h.lines[2].new_no, Some(2));
    assert_eq!(h.lines[3].new_no, Some(3));
    assert_eq!(h.lines[4].new_no, Some(4));
}

#[test]
fn head_side_lines() {
    let d = parse_unified(BASIC);
    let s = d.head_side_lines("src/a.rs");
    assert!(s.contains(&1) && s.contains(&2) && s.contains(&3) && s.contains(&4));
    assert_eq!(s.len(), 4);
}

#[test]
fn rename_and_new_and_deleted() {
    let t = "\
diff --git a/old.rs b/new.rs
similarity index 90%
rename from old.rs
rename to new.rs
--- a/old.rs
+++ b/new.rs
@@ -1,1 +1,1 @@
-x
+y
diff --git a/added.rs b/added.rs
new file mode 100644
--- /dev/null
+++ b/added.rs
@@ -0,0 +1,1 @@
+hi
diff --git a/gone.rs b/gone.rs
deleted file mode 100644
--- a/gone.rs
+++ /dev/null
@@ -1,1 +0,0 @@
-bye
";
    let d = parse_unified(t);
    assert_eq!(d.files.len(), 3);
    assert_eq!(d.files[0].status, FileStatus::Renamed);
    assert_eq!(d.files[0].old_path, "old.rs");
    assert_eq!(d.files[0].new_path, "new.rs");
    assert_eq!(d.files[1].status, FileStatus::Added);
    assert_eq!(d.files[1].new_path, "added.rs");
    assert_eq!(d.files[2].status, FileStatus::Deleted);
    // deleted file has no head-side lines
    assert!(d.head_side_lines("gone.rs").is_empty());
    // added file's new lines are head-side
    assert!(d.head_side_lines("added.rs").contains(&1));
}

#[test]
fn no_newline_marker() {
    let t = "\
diff --git a/f b/f
--- a/f
+++ b/f
@@ -1,1 +1,1 @@
-old
\\ No newline at end of file
+new
\\ No newline at end of file
";
    let d = parse_unified(t);
    assert_eq!(d.files[0].hunks[0].lines.len(), 2);
    assert_eq!(d.files[0].hunks[0].lines[1].kind, DiffLineKind::Add);
}

#[test]
fn hunk_containing() {
    let d = parse_unified(BASIC);
    let h = d.hunk_containing("src/a.rs", 3).unwrap();
    assert!(h.contains("newer") && h.contains('+'));
    assert!(d.hunk_containing("src/a.rs", 99).is_none());
}

#[test]
fn diff_context_exact_hit_is_unchanged() {
    let d = parse_unified(BASIC);
    assert_eq!(
        d.diff_context("src/a.rs", 3).unwrap(),
        concat!(
            "@@ -1,3 +1,4 @@ src/a.rs\n",
            "           1:1 fn a() {}\n",
            "-      2->     old\n",
            "+          ->2 new\n",
            "+          ->3 newer\n",
            "           3:4 ctx\n",
        )
    );
}

#[test]
fn diff_context_nearest_hunk_within_40_lines() {
    let d = parse_unified(&format!("{BASIC}@@ -88,2 +88,2 @@\n second\n hunk\n"));
    for (line, start, end) in [(0, 1, 4), (44, 1, 4), (48, 88, 89), (129, 88, 89)] {
        assert_eq!(
            d.diff_context("src/a.rs", line).unwrap(),
            format!(
                "Requested line src/a.rs:{line} is outside the diff; showing head-side range +{start}..{end}.\n{}",
                d.hunk_containing("src/a.rs", start).unwrap()
            )
        );
    }
    assert!(d.diff_context("src/a.rs", 130).is_err());
}

#[test]
fn diff_context_distant_miss_lists_at_most_20_ranges() {
    let mut text = BASIC.to_string();
    for start in 100..=120 {
        text.push_str(&format!("@@ -{start},1 +{start},1 @@\n context\n"));
    }
    let d = parse_unified(&text);
    let error = d.diff_context("src/a.rs", 999).unwrap_err();
    assert!(error.starts_with(
        "no hunk within 40 lines of src/a.rs:999; head-side hunk ranges: +1..4, +100..100"
    ));
    assert!(error.ends_with("+118..118, …"));
    assert!(!error.contains("+119..119"));
}

#[test]
fn diff_context_unchanged_file_suggests_read_file_and_renames_match() {
    let d = parse_unified(&BASIC.replace("a/src/a.rs", "a/src/old.rs"));
    assert_eq!(
        d.diff_context("src/unchanged.rs", 1).unwrap_err(),
        "src/unchanged.rs is not changed in this pull request; use read_file"
    );
    assert_eq!(
        d.diff_context("src/old.rs", 3),
        d.diff_context("src/a.rs", 3)
    );
    assert!(d.diff_context("src/old.rs", 5).unwrap().contains("+1..4"));
}

#[test]
fn diff_context_handles_empty_head_ranges_and_hunkless_files() {
    let d = parse_unified(
        "diff --git a/gone b/gone\n@@ -1,1 +0,0 @@\n-deleted\ndiff --git a/empty b/empty\n",
    );
    assert!(d.diff_context("gone", 1).unwrap().contains("+0,0 (empty)"));
    assert!(
        d.diff_context("gone", 41)
            .unwrap_err()
            .ends_with("+0,0 (empty)")
    );
    assert!(
        d.diff_context("empty", 1)
            .unwrap_err()
            .ends_with("ranges: none")
    );
}

fn added_file(path: &str, text: &str) -> String {
    format!("diff --git a/{path} b/{path}\n@@ -0,0 +1,1 @@\n+{text}\n")
}

#[test]
fn truncation_keeps_source_before_docs_and_omitted_hunks_remain_available() {
    let d = parse_unified(&format!(
        "{}{}",
        added_file("docs/a.md", &"prose ".repeat(100)),
        added_file("src/z.rs", "fn changed() {}")
    ));
    let budget = d.file_excerpt("docs/a.md").len();
    let rendered = d.render_truncated(budget);
    assert_eq!(d.omitted_files(budget), ["docs/a.md"]);
    assert!(rendered.contains("+fn changed() {}"));
    assert!(!rendered.contains("+prose"));
    assert!(rendered.contains("hunks still available through diff_context"));
    assert!(d.hunk_containing("docs/a.md", 1).unwrap().contains("prose"));
    assert!(d.diff_context("docs/a.md", 1).unwrap().contains("prose"));
}

#[test]
fn truncation_preserves_output_and_within_class_order_and_agrees_on_omissions() {
    let paths = [
        "docs/a.md",
        "src/z.rs",
        "src/a.rs",
        "tests/z.rs",
        "Cargo.toml",
        "Cargo.lock",
    ];
    let text: String = paths
        .iter()
        .map(|path| added_file(path, &format!("{path}{}", "x".repeat(1024))))
        .collect();
    let d = parse_unified(&text);
    let budget = d.file_excerpt("src/z.rs").len();
    let rendered = d.render_truncated(budget);
    assert!(rendered.contains("+src/z.rsx"));
    assert!(!rendered.contains("+src/a.rsx"));
    assert_eq!(rendered.len(), budget);
    assert_eq!(
        d.omitted_files(budget),
        [paths[0], paths[2], paths[3], paths[4], paths[5]]
    );
    assert!(d.render_truncated(0).is_empty());
    // Leave room for all notices without fitting a second file.
    let budget = budget + 850;
    let rendered = d.render_truncated(budget);
    assert!(rendered.len() <= budget);
    let sections: Vec<_> = rendered.split("diff --git ").skip(1).collect();
    let rendered_paths: Vec<_> = sections
        .iter()
        .map(|s| s.lines().next().unwrap().split(" b/").nth(1).unwrap())
        .collect();
    assert_eq!(rendered_paths, paths);
    let omitted: Vec<_> = sections
        .iter()
        .zip(&rendered_paths)
        .filter(|(s, _)| s.contains("[file diff omitted:"))
        .map(|(_, path)| *path)
        .collect();
    assert_eq!(d.omitted_files(budget), omitted);
    let budget: usize = paths[1..=4]
        .iter()
        .map(|path| d.file_excerpt(path).len())
        .sum();
    let rendered = d.render_truncated(budget);
    for path in &paths[1..=4] {
        assert!(rendered.contains(&format!("+{path}x")), "{path}");
    }
    assert_eq!(d.omitted_files(budget), ["docs/a.md", "Cargo.lock"]);
    assert_eq!(d.render_truncated(usize::MAX), d.render());
}

#[test]
fn hunk_lines_starting_with_triple_dash_or_plus_do_not_corrupt_paths_or_lines() {
    let raw = "\
diff --git a/schema.sql b/schema.sql
--- a/schema.sql
+++ b/schema.sql
@@ -1,3 +1,3 @@
 SELECT 1;
--- old sql comment
+++ count;
 SELECT 2;
";
    let d = parse_unified(raw);
    assert_eq!(d.files.len(), 1);
    let f = &d.files[0];
    assert_eq!(f.old_path, "schema.sql");
    assert_eq!(f.new_path, "schema.sql");
    assert_eq!(f.hunks[0].lines.len(), 4);
    assert_eq!(f.hunks[0].lines[1].text, "-- old sql comment");
    assert_eq!(f.hunks[0].lines[2].text, "++ count;");
    assert_eq!(f.hunks[0].lines[2].new_no, Some(2));
    assert_eq!(f.hunks[0].lines[3].new_no, Some(3));
}

#[test]
fn wide_diff_truncation_stays_bounded() {
    let mut raw = String::new();
    for i in 0..300 {
        raw.push_str(&format!(
            "diff --git a/sql/f{i:04}.sql b/sql/f{i:04}.sql\n--- /dev/null\n+++ b/sql/f{i:04}.sql\n@@ -0,0 +1,2 @@\n+SELECT {i};\n+SELECT {i} + 1;\n"
        ));
    }
    let d = parse_unified(&raw);
    let cap = 2000;
    let rendered = d.render_truncated(cap);
    assert!(
        rendered.len() <= cap,
        "rendered len {} exceeded cap {cap}",
        rendered.len()
    );
    assert!(rendered.contains("more file(s) omitted"), "{rendered}");

    // Wide hunk lines must not cause diff_context_bounded to drop the requested target line.
    let mut wide_hunk = String::from(
        "diff --git a/wide.txt b/wide.txt\n--- /dev/null\n+++ b/wide.txt\n@@ -0,0 +1,150 @@\n",
    );
    for i in 1..=150 {
        wide_hunk.push_str(&format!("+line-{i:03}-{}\n", "x".repeat(200)));
    }
    let wd = parse_unified(&wide_hunk);
    let ctx = wd.diff_context_bounded("wide.txt", 140, 2000).unwrap();
    assert!(ctx.contains("line-140-"), "{ctx}");
    assert!(ctx.len() <= 2000, "ctx len {} exceeded 2000", ctx.len());
}

#[test]
fn diff_context_bounded_caps_markers_prefix_and_wide_target_line() {
    let mut raw = String::from(
        "diff --git a/wide.txt b/wide.txt\n--- /dev/null\n+++ b/wide.txt\n@@ -0,0 +1,150 @@\n",
    );
    for i in 1..=150 {
        raw.push_str(&format!("+line-{i:03}-{}\n", "é".repeat(2000)));
    }
    let d = parse_unified(&raw);
    for cap in [0, 10, 60, 200, 1000, 4100, 9000] {
        let ctx = d.diff_context_bounded("wide.txt", 140, cap).unwrap();
        assert!(ctx.len() <= cap, "cap {cap}: len {}", ctx.len());
        if cap >= 200 {
            assert!(ctx.starts_with("@@ -0,0 +1,150 @@ wide.txt\n"), "{ctx}");
            assert!(ctx.contains("->140 line-140-"), "{ctx}");
            assert!(ctx.contains("...[10 later hunk lines omitted]\n"), "{ctx}");
        }
        // Caps too small for the whole requested line keep the header, both
        // markers and a shortened requested line rather than dropping it.
        if (200..=4100).contains(&cap) {
            assert!(
                ctx.contains("...[139 earlier hunk lines omitted]\n"),
                "{ctx}"
            );
            assert!(ctx.contains("é…\n"), "{ctx}");
        }
    }
    let full = d.diff_context_bounded("wide.txt", 140, 9000).unwrap();
    assert!(full.contains(&format!("line-140-{}\n", "é".repeat(2000))));

    // Requests just outside the hunk carry a prefix that is counted too.
    let mut near =
        String::from("diff --git a/n.txt b/n.txt\n--- a/n.txt\n+++ b/n.txt\n@@ -10,2 +10,2 @@\n");
    near.push_str(&format!(
        " ctx-{}\n-old\n+new-{}\n",
        "c".repeat(500),
        "n".repeat(500)
    ));
    let d = parse_unified(&near);
    let unbounded = d.diff_context("n.txt", 20).unwrap();
    assert!(unbounded.starts_with("Requested line n.txt:20 is outside the diff"));
    for cap in [0, 50, 150, 400, 800] {
        let ctx = d.diff_context_bounded("n.txt", 20, cap).unwrap();
        assert!(ctx.len() <= cap, "cap {cap}: len {}", ctx.len());
    }
    let ctx = d.diff_context_bounded("n.txt", 20, 400).unwrap();
    assert!(ctx.starts_with("Requested line n.txt:20"), "{ctx}");
    assert!(ctx.contains("->11 new-n") && ctx.contains("n…\n"), "{ctx}");
    let ctx = d.diff_context_bounded("n.txt", 20, 800).unwrap();
    assert!(ctx.contains("...[1 earlier hunk lines omitted]\n"), "{ctx}");
    assert!(
        ctx.contains(&format!("->11 new-{}\n", "n".repeat(500))),
        "{ctx}"
    );
    assert_eq!(
        d.diff_context_bounded("n.txt", 20, unbounded.len())
            .unwrap(),
        unbounded
    );
}

#[test]
fn header_paths_keep_their_spaces() {
    let d = parse_unified(
        "diff --git a/old file.rs b/old file.rs
deleted file mode 100644
--- a/old file.rs\t
+++ /dev/null
@@ -1 +0,0 @@
-x
diff --git a/libs/my lib.jar b/libs/my lib.jar
Binary files a/libs/my lib.jar and b/libs/my lib.jar differ
diff --git a/my .env b/moved to.env
similarity index 100%
rename from my .env
rename to moved to.env
diff --git \"a/t\\tb c\" \"b/t\\tb c\"
old mode 100644
new mode 100755
",
    );
    let paths: Vec<_> = d
        .files
        .iter()
        .map(|f| (f.old_path.as_str(), f.new_path.as_str()))
        .collect();
    assert_eq!(
        paths,
        [
            ("old file.rs", "old file.rs"),
            ("libs/my lib.jar", "libs/my lib.jar"),
            ("my .env", "moved to.env"),
            ("t\tb c", "t\tb c"),
        ]
    );
}

#[test]
fn deleted_files_yield_the_budget_to_surviving_ones() {
    let removed = "-old line\n".repeat(100);
    let raw = format!(
        "diff --git a/src/legacy.rs b/src/legacy.rs\ndeleted file mode 100644\n--- a/src/legacy.rs\n+++ /dev/null\n@@ -1,100 +0,0 @@\n{removed}\
         diff --git a/src/new.rs b/src/new.rs\nnew file mode 100644\n--- /dev/null\n+++ b/src/new.rs\n@@ -0,0 +1 @@\n+fn new() {{}}\n\
         diff --git a/Cargo.lock b/Cargo.lock\n--- a/Cargo.lock\n+++ b/Cargo.lock\n@@ -1 +1 @@\n-old\n+new\n"
    );
    let d = parse_unified(&raw);
    let whole = d.render();
    // within budget the order and content do not change
    assert_eq!(d.render_truncated(whole.len()), whole);
    // lockfiles go first, then deleted source, then surviving source
    assert_eq!(d.omitted_files(whole.len() - 1), ["Cargo.lock"]);
    // room for the deleted file alone: it would fit if it came first
    let limit = d.file_excerpt("src/legacy.rs").len();
    assert!(
        d.omitted_files(limit)
            .contains(&"src/legacy.rs".to_string())
    );
    assert!(d.render_truncated(limit).contains("+fn new() {}"));
}

#[test]
fn excerpts_of_a_large_deleted_file_show_the_cited_old_lines() {
    let removed: String = (1..=600).map(|n| format!("-old {n}\n")).collect();
    let d = parse_unified(&format!(
        "diff --git a/a.rs b/a.rs\ndeleted file mode 100644\n--- a/a.rs\n+++ /dev/null\n@@ -1,600 +0,0 @@\n{removed}"
    ));
    let excerpt = d.excerpt_around("a.rs", &[500, 20], 2000);
    for line in ["old 500\n", "old 499\n", "old 20\n"] {
        assert!(excerpt.contains(line), "{excerpt}");
    }
    for cap in [0, 50, 400, 2000] {
        assert!(d.excerpt_around("a.rs", &[500, 20], cap).len() <= cap);
    }
}
