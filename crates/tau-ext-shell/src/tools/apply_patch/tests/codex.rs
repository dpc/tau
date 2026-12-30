//! Offline compatibility fixtures. Captured with codex-cli 0.174.0:
//! in a temporary directory write `original` to `fixture`, then run
//! `codex --codex-run-as-apply-patch "$patch"` with the patch below.
//! `None` means nonzero exit and unchanged file. Compare bytes, not messages.

use super::*;

fn run_patch(dir: &Path, patch: String) -> Result<ToolOutput, ToolFailure> {
    let args = CborValue::Text(patch);
    let mut world = ShellWorld::new(dir.to_owned(), false);
    apply_patch(&args, &mut world)
}

#[test]
fn patch_boundaries() {
    let temp = tempfile::tempdir().expect("tempdir");
    let path = temp.path().join("f");
    let patch = "*** Begin Patch\n*** Update File: f\n@@\n-a\n+x\n*** End Patch";
    for (wrapped, accepted) in [
        (patch.replace('\n', "\r\n"), true),
        (patch.replace('\n', "\r"), false),
        (patch.replace("Begin Patch", "Begin Patch "), true),
        (patch.replace("*** End Patch", "  *** End Patch"), true),
        (patch.replace("*** Update", "  *** Update"), true),
        (patch.replace(": f", ": f  "), true),
        (patch.replace("*** Update", "\n*** Update"), false),
        (format!("{patch}\n*** End Patch"), true),
        (
            format!("{patch}\n*** Add File: g\n+x\n*** End Patch"),
            false,
        ),
        (format!("<<EOF\n{patch}\nEOF"), true),
        (format!("<<'EOF'\n{patch}\nEOF"), true),
        (format!("<<\"EOF\"\n{patch}\nEOF"), true),
        (format!("<<'EOF'\n{patch}\n  EOF"), true),
        (format!("<<EOF\n{patch}\nxEOF"), true),
        (format!("<<EOF\n{patch}\nEOF;"), false),
        (format!("<<EOF\r\r\n{patch}\nEOF"), false),
        (format!("<< EOF\n{patch}\nEOF"), false),
        (format!("<<PATCH\n{patch}\nPATCH"), false),
        (format!("apply_patch <<EOF\n{patch}\nEOF"), false),
    ] {
        std::fs::write(&path, "a\n").expect("write fixture");
        let result = run_patch(temp.path(), wrapped.clone());
        assert_eq!(result.is_ok(), accepted, "{wrapped:?}: {result:?}");
        assert_eq!(
            std::fs::read_to_string(&path).expect("read fixture"),
            if accepted { "x\n" } else { "a\n" }
        );
        assert!(!temp.path().join("g").exists());
    }
}

// Start with f = "a\n". Check both files even on error: parsing is
// all-or-nothing, but a later application error can leave earlier writes.
#[test]
fn file_operations() {
    for (body, accepted, f, g) in [
        ("*** Add File: g", true, Some("a\n"), Some("")),
        (
            "*** Add File: g\n+first\n+\n+last",
            true,
            Some("a\n"),
            Some("first\n\nlast\n"),
        ),
        ("*** Add File: g\nunprefixed", false, Some("a\n"), None),
        (
            "*** Update File: f\n*** Move to: g",
            false,
            Some("a\n"),
            None,
        ),
        (
            "*** Update File: f\n*** Move to: g   \n@@\n-a\n+x",
            true,
            None,
            Some("x\n"),
        ),
        (
            "*** Update File: f\n*** Move to: g\n-a\n+x\n*** Delete File: g",
            true,
            None,
            None,
        ),
        (
            "*** Delete File: f\n*** Add File: f\n+replaced",
            true,
            Some("replaced\n"),
            None,
        ),
        (
            "*** Update File: f\n-a\n+A\n*** Update File: f\n-A\n+B",
            true,
            Some("B\n"),
            None,
        ),
        (
            "*** Add File: g\n+created\n*** Update File: f\n@@",
            false,
            Some("a\n"),
            None,
        ),
        (
            "*** Add File: g\n+created\n*** Update File: f\n@@\n-missing\n+no",
            false,
            Some("a\n"),
            Some("created\n"),
        ),
        (
            "*** Add File: g\n+created\n*** Delete File: missing",
            false,
            Some("a\n"),
            Some("created\n"),
        ),
        (
            "*** Update File: f\n@@\n-a\n+x\n *** Add File: g\n+hi",
            false,
            Some("a\n"),
            None,
        ),
    ] {
        let temp = tempfile::tempdir().expect("tempdir");
        let dir = temp.path();
        std::fs::write(dir.join("f"), "a\n").expect("write fixture");
        let result = run_patch(dir, format!("*** Begin Patch\n{body}\n*** End Patch"));
        assert_eq!(result.is_ok(), accepted, "{body:?}: {result:?}");
        for (name, expected) in [("f", f), ("g", g)] {
            let path = dir.join(name);
            if let Some(expected) = expected {
                assert_eq!(
                    std::fs::read_to_string(path).expect("read fixture"),
                    expected,
                    "{body:?}"
                );
            } else {
                assert!(!path.exists(), "{body:?}");
            }
        }
    }
}

/// Tau targets a single environment and protects existing destinations.
/// The standalone Codex CLI accepts these inputs, even removing a self-move.
#[test]
fn tau_safeguards() {
    for body in [
        "*** Environment ID: foo\n*** Update File: f\n-a\n+x",
        "*** Add File: f\n+x",
        "*** Update File: f\n*** Move to: f\n-a\n+x",
        "*** Update File: f\n*** Move to: h\n-a\n+x",
    ] {
        let temp = tempfile::tempdir().expect("tempdir");
        let dir = temp.path();
        std::fs::write(dir.join("f"), "a\n").expect("write fixture");
        std::fs::write(dir.join("h"), "keep\n").expect("write fixture");
        run_patch(dir, format!("*** Begin Patch\n{body}\n*** End Patch")).expect_err(body);
        assert_eq!(
            std::fs::read_to_string(dir.join("f")).expect("read fixture"),
            "a\n"
        );
        assert_eq!(
            std::fs::read_to_string(dir.join("h")).expect("read fixture"),
            "keep\n"
        );
    }
}

#[test]
fn update_file() {
    let temp = tempfile::tempdir().expect("tempdir");
    let path = temp.path().join("fixture");
    for &(original, body, expected) in UPDATES {
        std::fs::write(&path, original).expect("write fixture");
        let result = run_patch(
            temp.path(),
            format!("*** Begin Patch\n*** Update File: fixture\n{body}\n*** End Patch\n"),
        );
        assert_eq!(
            result.is_ok(),
            expected.is_some(),
            "{original:?} {body:?}: {result:?}"
        );
        assert_eq!(
            std::fs::read_to_string(&path).expect("read fixture"),
            expected.unwrap_or(original),
            "{original:?} {body:?}"
        );
    }
}

#[rustfmt::skip]
const UPDATES: &[(&str, &str, Option<&str>)] = &[
    // Source endings, appends and blank lines
    ("", "@@\n+x", Some("x\n")),
    ("", "@@\n+", Some("\n")),
    ("", "@@\n-x", None),
    ("a", "@@\n+b", Some("a\nb\n")),
    ("a", "@@\n a", Some("a\n")),
    ("a", "@@\n-a", Some("")),
    ("a\n", "@@\n-a", Some("")),
    ("a\n", "@@\n-a\n+", Some("\n")),
    ("a\n", "@@\n-a\n+b\n+", Some("b\n\n")),
    ("a\n", "@@\n+", Some("a\n\n")),
    ("a\n\n", "@@\n+b", Some("a\n\nb\n")),
    ("a\n\n\n", "@@\n+b\n+", Some("a\n\n\nb\n\n")),
    ("\n", "@@\n+b", Some("\nb\n")),
    ("\n", "@@\n-", Some("")),
    ("\n\n", "@@\n-", Some("\n")),
    ("a\nb", "@@\n-a\n+x", Some("x\nb\n")),
    ("a\nb\n\n", "@@\n-b", Some("a\n\n")),
    ("a\n\nb\n", "@@\n-a\n+x", Some("x\n\nb\n")),
    ("a\n\nb\n", "@@\n a\n\n-b\n+c", Some("a\n\nc\n")),
    ("a\n\nb\n", "@@\n a\n \n-b\n+c", Some("a\n\nc\n")),
    ("a\n\nb\n", "@@\n a\n-\n b", Some("a\nb\n")),
    ("a\nb\n", "@@\n a\n+\n b", Some("a\n\nb\n")),
    ("a\n", "@@\n+b\n@@\n+c", Some("a\nb\nc\n")),
    ("a\nb\n", "@@\n+c\n@@\n-a\n+x", Some("x\nb\nc\n")),
    // Retain line endings on context, choose first style for new lines
    ("a\r\nb\r\nc\r\n", "@@\n a\n-b\n+B", Some("a\r\nB\r\nc\r\n")),
    ("a\r\nb\r\nc", "@@\n-b\n+x\n+y", Some("a\r\nx\r\ny\r\nc\r\n")),
    ("a\r\nb", "@@\n+c", Some("a\r\nb\r\nc\r\n")),
    ("a\rb\rc\r", "@@\n a\n-b\n+x\n c", Some("a\rx\rc\r")),
    ("a\rb\r\nc\n", "@@\n-b\n+x", Some("a\rx\rc\n")),
    ("a\nb\r\nc\r", "@@\n a\n b\n-c\n+x", Some("a\nb\r\nx\n")),
    ("a\r\nb\nc\rd\r\n", "@@\n a\n+b\n b\n-c\n d", Some("a\r\nb\r\nb\nd\r\n")),
    ("a\nb\r\nc\rd", "@@\n a\n-b\n+b\n c", Some("a\nb\nc\rd\n")),
    ("a\r\n\r\n", "@@\n+x", Some("a\r\n\r\nx\r\n")),
    ("a\r\n\r\nb\r\n", "@@\n a\n \n-b\n+x", Some("a\r\n\r\nx\r\n")),
    ("a\nb\r\nc\r", "@@\n a\n b\n c", Some("a\nb\r\nc\r")),
    ("a\r\nb\nc\n", "@@\n-a\n-b\n-c\n+x", Some("x\r\n")),
    ("\r", "@@\n+b", Some("\rb\r")),
    ("\r\n", "@@\n-", Some("")),
    ("a\r\nb\r\n", "@@\n+x\n a\n+y\n b\n+z", Some("x\r\na\r\ny\r\nb\r\nz\r\n")),
    // We accept this rare mixed-ending case, as does Codex 0.174:
    // preserving bytes can join CR and LF into one ending, losing a blank line.
    ("a\rb\n\nc\n", "@@\n-b", Some("a\r\nc\n")),
    ("a\nb\rc\n", "@@\n b\n+\n c", Some("a\nb\r\nc\n")),
    // Matching, original context and interleaved replacements
    ("a\nb\nc\n", "@@\n a\n-b\n+B\n c", Some("a\nB\nc\n")),
    ("if ok:\n    a()\n    b()\n", "@@\n a()\n-    b()\n+    c()", Some("if ok:\n    a()\n    c()\n")),
    ("  a  \n b\n\tc\n", "@@\n a\n-b\n+B\n c", Some("  a  \nB\n\tc\n")),
    ("a \nb\t\nc  \n", "@@\n a\n-b\n+B\n c", Some("a \nB\nc  \n")),
    ("  a \n\tb\n c\n", "@@\n a\n b\n c", Some("  a \n\tb\n c\n")),
    ("a\nb\n", "@@\n  a\n-b\n+B", Some("a\nB\n")),
    ("  a\nb\n", "@@\n-a\n+a\n b", Some("a\nb\n")),
    ("a\n  b\n", "@@\n a\n-b\n+B", Some("a\nB\n")),
    ("  a\nx\n", "@@\n+f\n a\n+g\n-x\n+h", Some("f\n  a\ng\nh\n")),
    ("a\n b\nc\n  d\ne\n", "@@\n-a\n+x\n b\n-c\n+y\n+z\n d\n-e", Some("x\n b\ny\nz\n  d\n")),
    ("a\nb\nc\nd\ne\n", "@@\n-a\n b\n+x\n c\n-d\n e\n+y", Some("b\nx\nc\ne\ny\n")),
    ("a\nb\nc\n", "@@\n a\n+b\n b\n+c\n c", Some("a\nb\nb\nc\nc\n")),
    ("a\nb\n", "@@\n+p\n a\n-q", None),
    ("a\n", "@@\n a\n b", None),
    ("a\nb\n", "@@\n-x\n+y", None),
    ("a\nb\n", "@@\n-a\n+x\n@@\n-q\n+y", None),
    (" a\na \na\n", "@@\n-a\n+x", Some(" a\na \nx\n")),
    (" a\na \n", "@@\n-a\n+x", Some(" a\nx\n")),
    ("a\na\n", "@@\n-a\n+x", Some("x\na\n")),
    ("a\nb\na\nb\n", "@@\n-a\n+x\n@@\n-a\n+y", Some("x\nb\ny\nb\n")),
    ("a\nb\nc\n", "@@\n a\n@@\n-a\n+x", None),
    ("x\na\nx\n", "@@\n x\n@@\n-x\n+y", Some("x\na\ny\n")),
    ("a\nb\nc\n", "@@\n b\n@@\n-c\n+x", Some("a\nb\nx\n")),
    ("a  b\n", "@@\n-a b\n+x", None),
    ("A\n", "@@\n-a\n+x", None),
    // EOF, ordering and trailing empty retry
    ("a\nb\na\n", "@@\n-a\n+x\n*** End of File", Some("a\nb\nx\n")),
    ("a\nb\n", "@@\n-a\n+x\n*** End of File", None),
    ("a\nb\n", "@@\n-b\n+x\n*** End of File", Some("a\nx\n")),
    ("a\nb\nc\n", "@@\n-b\n-c\n+x\n@@\n-c\n+y\n*** End of File", None),
    ("a\n", "@@\n a\n@@\n-a\n+x\n*** End of File", None),
    ("a\nb\nc\n", "@@\n-a\n+x\n@@\n-b\n-c\n+y\n*** End of File", Some("x\ny\n")),
    ("a\nb\n", "@@\n-a\n+x\n@@\n+b\n*** End of File", Some("x\nb\nb\n")),
    ("a\n", "@@\n a\n+x\n \n*** End of File", Some("a\nx\n")),
    ("a\n", "@@\n-a\n+b\n ", Some("b\n")),
    ("a\n", "@@\n-a\n-\n+b\n+", Some("b\n")),
    ("a\n", "@@\n-a\n-\n+b", Some("b\n")),
    ("a\n", "@@\n-a\n-\n-\n+b", None),
    ("a\nb\n", "@@\n-a\n-\n+x", Some("x\nb\n")),
    ("a\n\nb\n", "@@\n-a\n-\n+x", Some("x\nb\n")),
    ("a\nb\n", "@@\n-\n+x", Some("x\na\nb\n")),
    ("a\nb\n", "@@\n \n+x", Some("\nx\na\nb\n")),
    ("a\nb\n", "@@\n+x\n ", Some("x\na\nb\n")),
    ("a\nb\n", "@@\n a\n@@\n \n+x", Some("a\n\nx\nb\n")),
    ("a\nb\n", "@@\n a\n@@\n-\n+x\n*** End of File", Some("a\nx\nb\n")),
    ("a\nb\n", "@@\n-a\n+x\n*** End of File\n@@\n-b\n+y", None),
    ("a\nb\n", "@@\n-b\n+x\n*** End of File\n@@\n+y", Some("a\nx\ny\n")),
    ("a\nb\n", "@@\n-b\n+x\n*** End of File\n", Some("a\nx\n")),
    ("a\nb\n", "@@\n-b\n+x\n*** End of File\n+y", None),
    ("a\n  a\n", "@@\n-a\n+x\n*** End of File", Some("a\nx\n")),
    ("a\n", "@@\n-a\n+x\n@@\n+y", Some("x\ny\n")),
    ("a\n", "@@\n-a\n+x\n@@\n-y\n+z", None),
    // Unicode folding only after stricter passes
    ("a‐‑‒–—―−b\n", "@@\n-a-------b\n+x", Some("x\n")),
    ("a‘’‚‛b\n", "@@\n-a''''b\n+x", Some("x\n")),
    ("a“”„‟b\n", "@@\n-a\"\"\"\"b\n+x", Some("x\n")),
    ("a\u{a0}\u{2002}\u{2003}\u{2004}\u{2005}\u{2006}\u{2007}\u{2008}\u{2009}\u{200a}\u{202f}\u{205f}\u{3000}b\n", "@@\n-a             b\n+x", Some("x\n")),
    ("a\u{2001}b\n", "@@\n-a b\n+x", None),
    ("a\u{200b}b\n", "@@\n-a b\n+x", None),
    ("a…b\n", "@@\n-a...b\n+x", None),
    ("a—b\na-b\n", "@@\n-a-b\n+x", Some("a—b\nx\n")),
    ("a—b\n a-b \n", "@@\n-a-b\n+x", Some("a—b\nx\n")),
    ("a-b\n", "@@\n-a—b\n+x", Some("x\n")),
    ("  a—b  \r\nc\n", "@@\n a-b\n-c\n+x", Some("  a—b  \r\nx\r\n")),
    ("«a»\n", "@@\n-\"a\"\n+x", None),
    ("“a”\nx\n", "@@\n \"a\"\n-x\n+y", Some("“a”\ny\n")),
    ("café\n", "@@\n-café\n+x", None),
    ("a\u{a0}b\nc\n", "@@\n a b\n-c\n+z", Some("a\u{a0}b\nz\n")),
    ("\u{feff}a\n", "@@\n-a\n+x", None),
    ("\u{feff}a\n", "@@\n-\u{feff}a\n+x", Some("x\n")),
    ("🥑\n汉字\n", "@@\n 🥑\n-汉字\n+新", Some("🥑\n新\n")),
    // Anchors, omitted first header and malformed changes
    ("a\nb\n", "-a\n+x", Some("x\nb\n")),
    ("a\nb\n", " a\n-b\n+x", Some("a\nx\n")),
    ("a\nb\n", "+x", Some("a\nb\nx\n")),
    ("a\nb\n", " a\n@@\n-b\n+x", Some("a\nx\n")),
    ("a\nb\n", "@@ a\n-b\n+x", Some("a\nx\n")),
    ("a\nb\n", "@@ a\n-a\n+x", None),
    ("a\nb\n", "@@ a\n+x", Some("a\nb\nx\n")),
    ("a\nb\n", "@@ q\n+x", None),
    ("a\nb\n", "@@ b\n@@ a\n+x", None),
    ("a\nb\n", "@@ a\n@@ b\n+x", None),
    ("a\nb\n", "@@\n@@\n+x", None),
    ("a\nb\n", "@@\n@@ a\n-b\n+x", None),
    ("a\nb\n", "@@ a\n@@\n-b\n+x", None),
    ("a\nb\n", "@@ a\n b", Some("a\nb\n")),
    ("a\nb\n", "@@\n a\n@@ b\n+x", Some("a\nb\nx\n")),
    ("a\nb\n", "@@ a\n b\n@@ a\n+x", None),
    ("a\nb\na\nb\n", "@@ a\n-b\n+x\n@@ a\n-b\n+y", Some("a\nx\na\ny\n")),
    ("a\nb\na\nb\n", "@@ a\n-b\n+x\n*** End of File", Some("a\nb\na\nx\n")),
    ("a—b\nx\n", "@@ a-b\n-x\n+y", Some("a—b\ny\n")),
    ("  a \nb\n", "@@ a\n-b\n+x", Some("  a \nx\n")),
    ("a\nb\n", "@@ -1 +1 @@\n-a\n+x", None),
    ("a\nb\n", "@@ \n-a\n+x", Some("x\nb\n")),
    ("\na\n", "@@ \n-a\n+x", Some("\nx\n")),
    ("a\nb\n", "@@a\n-b\n+x", None),
    ("a\nb\n", "@@\t\n-a\n+x", Some("x\nb\n")),
    ("a\nb\n", "@@", None),
    ("a\nb\n", "@@ a", None),
    ("a\nb\n", "@@\n*** End of File", None),
    ("a\nb\n", "-a\n+x\n@@", None),
    ("a\nb\n", "@@\n-b\n+x\n@@ q", None),
    ("a\nb\n", "@@\na\n-b\n+x", None),
    ("a\nb\n", "@@\n-b\n+x\nq", None),
    ("a\nb\n", "@@\n-b\n+x\n*** End of File\n@@", None),
    ("a\nb\n", "\n@@\n-a\n+x", Some("x\nb\n")),
    ("a\nb\n", "\n-a\n+x", None),
    ("a\nb\n", "@@\n\n-a\n+x", None),
    ("a\nb\n", "@@\n-a\n+x\n", Some("x\nb\n")),
    ("a\nb\n", "+*** End Patch", Some("a\nb\n*** End Patch\n")),
    ("a\nb\n", "+@@", Some("a\nb\n@@\n")),
    ("a\nb\n", "++added\n+---", Some("a\nb\n+added\n---\n")),
    ("a\nb\n", "@@\n+f\n*** Bogus", None),
    ("a\nb\n", "*** End of File", None),
    ("a\nb\n", "@@\n-x\n+y\n*** End of File", None),
    ("a\nb\n", "@@\n a\n@@\n b\n*** End of File", Some("a\nb\n")),
    ("a\n", "@@\n+first\n@@\n a\n+second", Some("a\nfirst\nsecond\n")),
    ("a\n", "*** End of File\n-a\n+A", Some("A\n")),
    ("a\n", "@@\n-a\n+A\n*** End of File  \n", Some("A\n")),
    ("a\n", "-a\n+x\r\r", Some("x\n")),
    ("a\n", "-a\n+x\r\r\r", Some("x\r\n")),
    ("a\n", "-a\n+x\n*** End Patch\n\t", Some("x\n")),
    ("a\n", "-a\n+x\n*** End Patch\n*** End Patch", None),
    ("a\n", "-a\n+x\n *** End Patch", None),
];
