use std::path::Path;

use ocu_overlay::digest::{tokens, Context, Refusal, Table, CAP_TOKENS};

const CALC: &str = include_str!("fixtures/calc-tree.txt");
const TEXT_EDIT: &str = include_str!("fixtures/te-tree.txt");

fn cx(app: &'static str) -> Context<'static> {
    Context {
        app,
        window: "w1",
        gated: |_| false,
    }
}

fn seen(tree: &str) -> (Table, String) {
    let mut table = Table::default();
    let digest = table.full(&cx("Calculator"), tree);
    (table, digest)
}

fn edit(tree: &str, from: &str, to: &str) -> String {
    assert!(tree.contains(from), "fixture lacks {from}");
    tree.replacen(from, to, 1)
}

/// Ids as the engine hands them out: in reading order, afresh on every read.
fn renumber(tree: &str) -> String {
    let mut n = 0;
    tree.lines()
        .map(|line| match line.split_once("[e") {
            Some((indent, rest)) if indent.trim().is_empty() => {
                n += 1;
                let body = rest.split_once(']').unwrap().1;
                format!("{indent}[e{}]{body}\n", n - 1)
            }
            _ => format!("{line}\n"),
        })
        .collect()
}

fn without(tree: &str, start: &str) -> String {
    assert!(tree.contains(start), "fixture lacks {start}");
    let kept: Vec<&str> = tree
        .lines()
        .filter(|l| !l.trim_start().starts_with(start))
        .collect();
    renumber(&kept.join("\n"))
}

const CALC_DIGEST: &str = r#"v1 Calculator "Calculator" w1 230x408 focus:-
row [e26] "Show Sidebar" [e27] "Mode"
[e2] Text "0.005×100"
[e4] Text "0.5"
row [e5] "Delete" [e6] "All Clear" [e7] "Percent" [e8] "Divide"
row [e9] "7" [e10] "8" [e11] "9" [e12] "Multiply"
row [e13] "4" [e14] "5" [e15] "6" [e16] "Subtract"
row [e17] "1" [e18] "2" [e19] "3" [e20] "Add"
row [e21] "Change Sign" [e22] "0" [e23] "Point" [e24] "Equals"
more:0 pixels:no
"#;

#[test]
fn calculator_digest_is_golden_and_small() {
    let (_, digest) = seen(CALC);
    assert_eq!(digest, CALC_DIGEST);
    assert!(digest.chars().count() < 600, "{}", digest.chars().count());
}

#[test]
fn readout_change_is_one_line() {
    let (mut table, _) = seen(CALC);
    let after = edit(
        CALC,
        "\"\u{200e}0.5\" @(176,89 44x36)",
        "\"\u{200e}8\" @(196,89 24x36)",
    );
    assert_eq!(
        table.after(&cx("Calculator"), &after, "click e23: ok"),
        "v2 after click e23: ok\n~ e4 \"8\"\n"
    );
    assert_eq!(
        table.after(&cx("Calculator"), &after, "wait e4: ok"),
        "v3 after wait e4: ok\n"
    );
}

#[test]
fn removed_button_is_a_minus_line_though_engine_ids_shift() {
    let (mut table, _) = seen(CALC);
    let after = without(CALC, "[e9] Button desc=\"7\"");
    assert_eq!(
        table.after(&cx("Calculator"), &after, "click e6: ok"),
        "v2 after click e6: ok\n- e9\n"
    );
    assert_eq!(table.resolve("e9", &after), Err(Refusal::Missing));
    assert_eq!(table.resolve("e10", &after), Ok("e9".into()));
}

#[test]
fn role_change_is_refused() {
    let (table, _) = seen(CALC);
    let after = edit(CALC, "[e9] Button desc=\"7\"", "[e9] CheckBox desc=\"7\"");
    assert_eq!(table.resolve("e9", &after), Err(Refusal::RoleChanged));
}

#[test]
fn renamed_button_in_place_keeps_its_handle() {
    let (mut table, _) = seen(CALC);
    let after = edit(CALC, "desc=\"All Clear\"", "desc=\"Clear\"");
    assert_eq!(table.resolve("e6", &after), Ok("e6".into()));
    assert_eq!(
        table.after(&cx("Calculator"), &after, "click e9: ok"),
        "v2 after click e9: ok\n~ e6 \"Clear\"\n"
    );
}

#[test]
fn identical_twins_are_ambiguous() {
    let line = "  [e1] Button desc=\"Go\" @(10,10 40x20) actions=press\n";
    let tree = format!("[e0] Window \"W\" @(0,0 100x100)\n{line}");
    let (table, _) = seen(&tree);
    let doubled = renumber(&format!("{tree}{line}"));
    assert_eq!(table.resolve("e1", &doubled), Err(Refusal::Ambiguous));
}

fn list(names: &[&str]) -> String {
    let mut tree = "[e0] Window \"W\" @(0,0 300x600)\n  [e1] List @(0,0 300x600)\n".to_string();
    for (i, name) in names.iter().enumerate() {
        tree += &format!(
            "    [e{}] Button \"{name}\" @(0,{} 300x30) actions=press\n",
            i + 2,
            i * 40
        );
    }
    tree
}

#[test]
fn shifted_rows_follow_their_names_not_their_places() {
    let (table, _) = seen(&list(&["Ann", "Bob", "Cat"]));
    let after = list(&["Bob", "Cat"]);
    assert_eq!(table.resolve("e2", &after), Err(Refusal::Missing));
    assert_eq!(table.resolve("e3", &after), Ok("e2".into()));
    assert_eq!(table.resolve("e4", &after), Ok("e3".into()));
}

#[test]
fn cells_are_named_by_their_text_and_long_lists_collapse() {
    let (_, digest) = seen(TEXT_EDIT);
    assert!(
        digest.contains("list e2 \"sidebar\" 15 rows, showing 12 around selection\n"),
        "{digest}"
    );
    assert!(digest.contains("[e4] Cell \"TextEdit\"\n"), "{digest}");
    assert!(!digest.contains("Text \"TextEdit\""), "{digest}");
    // The thirteenth row on, and what lies below the window.
    assert!(!digest.contains("\"Network\""), "{digest}");
    assert!(tokens(&digest) <= CAP_TOKENS);
}

#[test]
fn secure_fields_and_offscreen_rows_are_never_listed() {
    let tree = "[e0] Window \"Login\" @(0,0 300x200)\n\
        \x20 [e1] SecureTextField \"Password\" @(10,10 100x20) actions=confirm\n\
        \x20 [e2] TextField \"PIN\" value=\"••••\" @(10,40 100x20) actions=confirm\n\
        \x20 [e3] TextField \"User\" @(10,70 100x20) actions=confirm focused\n\
        \x20 [e4] Button \"Below\" @(10,900 50x20) actions=press\n\
        \x20 [e5] Button \"Send\" @(10,100 50x20) actions=press disabled\n";
    let mut table = Table::default();
    let digest = table.full(
        &Context {
            app: "Mail",
            window: "w3",
            gated: |name| name == "Send",
        },
        tree,
    );
    assert_eq!(
        digest,
        "v1 Mail \"Login\" w3 300x200 focus:e3\n[e3*] TextField \"User\" =\"\"\n\
         [e5!-] \"Send\"\nmore:0 pixels:no\n"
    );
}

#[test]
fn full_digest_returns_on_window_modal_churn_and_age() {
    let full = |text: &str| text.contains("more:") && text.contains("pixels:no");
    let (mut table, _) = seen(CALC);
    assert!(full(&table.after(&cx("TextEdit"), CALC, "x: ok")));

    let sheet = format!(
        "{CALC}  [e31] Sheet @(0,50 230x100)\n    [e32] Button \"Discard\" @(20,70 80x20) actions=press\n"
    );
    let shown = table.after(&cx("TextEdit"), &sheet, "x: ok");
    assert!(full(&shown), "{shown}");
    assert_eq!(shown.lines().nth(1), Some("[e32] \"Discard\""), "{shown}");

    let (mut table, _) = seen(&list(&["a", "b", "c", "d", "e"]));
    let churned = list(&["v", "w", "x", "d", "e"]);
    assert!(full(&table.after(&cx("Calculator"), &churned, "x: ok")));

    let (mut table, _) = seen(CALC);
    for version in 2..9 {
        let text = table.after(&cx("Calculator"), CALC, "x: ok");
        assert!(!full(&text), "v{version}: {text}");
    }
    assert!(full(&table.after(&cx("Calculator"), CALC, "x: ok")));
}

/// 90 toolbar buttons, a focused field, a 200-row table and 40 rows below the
/// window.
fn large() -> String {
    let mut tree = "[e0] Window \"Inbox\" @(0,0 1200x800)\n".to_string();
    let mut id = 0;
    let mut add = |tree: &mut String, depth: usize, body: String| {
        id += 1;
        *tree += &format!("{}[e{id}] {body}\n", "  ".repeat(depth));
    };
    for i in 0..90 {
        add(
            &mut tree,
            1,
            format!(
                "Button \"Toolbar action number {i}\" @({},{} 100x20) actions=press",
                (i % 10) * 110,
                (i / 10) * 24
            ),
        );
    }
    add(
        &mut tree,
        1,
        "TextField \"Search\" value=\"ann\" @(0,230 200x20) actions=confirm focused".into(),
    );
    add(&mut tree, 1, "ScrollArea @(0,260 1200x500)".into());
    add(
        &mut tree,
        2,
        "Table desc=\"Inbox\" @(0,260 1200x4000)".into(),
    );
    for i in 0..200 {
        let y = 260 + i * 20;
        add(&mut tree, 3, format!("Row @(0,{y} 1200x20)"));
        add(&mut tree, 4, format!("Cell @(0,{y} 1200x20)"));
        add(
            &mut tree,
            5,
            format!("StaticText \"Message {i} subject\" @(0,{y} 400x20)"),
        );
    }
    for i in 0..40 {
        add(
            &mut tree,
            1,
            format!(
                "Button \"Offscreen {i}\" @(0,{} 90x20) actions=press",
                900 + i * 24
            ),
        );
    }
    tree
}

#[test]
fn large_tree_is_capped_and_ranked() {
    let tree = large();
    let (mut table, digest) = seen(&tree);
    assert!(tokens(&digest) <= CAP_TOKENS, "{} tokens", tokens(&digest));
    assert!(digest.contains("[e91*] TextField \"Search\""), "{digest}");
    assert!(digest.contains("list e93 \"Inbox\" 200 rows, showing 12 around selection"));
    assert!(!digest.contains("Offscreen"), "{digest}");
    let more: usize = digest
        .rsplit_once("more:")
        .and_then(|(_, t)| t.split(' ').next())
        .unwrap()
        .parse()
        .unwrap();
    assert!(more > 0, "{digest}");
    // What was cut is not news on the next read.
    assert_eq!(
        table.after(&cx("Calculator"), &tree, "x: ok"),
        "v2 after x: ok\n"
    );
}

/// Every captured tree from a real app in `fixtures/large`.
#[test]
fn captured_large_trees_fit_the_cap() {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/large");
    let files: Vec<_> = std::fs::read_dir(&dir)
        .map(|d| d.map(|e| e.unwrap().path()).collect())
        .unwrap_or_default();
    assert!(!files.is_empty(), "no captured trees in {}", dir.display());
    for file in files {
        let tree = std::fs::read_to_string(&file).unwrap();
        let (_, digest) = seen(&tree);
        let name = file.file_name().unwrap().to_string_lossy().to_lowercase();
        assert!(
            tokens(&digest) <= CAP_TOKENS,
            "{name}: {} tokens",
            tokens(&digest)
        );
        assert!(digest.lines().count() > 2, "{name}: nothing listed");
        let focus = digest
            .lines()
            .next()
            .unwrap()
            .rsplit_once("focus:")
            .unwrap()
            .1;
        if focus != "-" {
            assert!(digest.contains(&format!("[{focus}*")), "{name}: {digest}");
        }
        if name.contains("mail") {
            assert!(
                digest.contains("rows, showing 12 around selection"),
                "{name}"
            );
        }
        // On a first read a handle is the engine's id, so its frame is checkable.
        let frame = |line: &str| -> Option<[f64; 4]> {
            let text = &line[line.rfind(" @(")? + 3..];
            let v: Vec<f64> = text[..text.find(')')?]
                .split([',', ' ', 'x'])
                .filter_map(|p| p.parse().ok())
                .collect();
            v.try_into().ok()
        };
        let [_, _, width, height] = tree.lines().find_map(frame).unwrap();
        let in_menu = tree.contains("] Menu ") || tree.contains("] Popover ");
        for part in digest.split("[e").skip(1) {
            let id: String = part.chars().take_while(char::is_ascii_digit).collect();
            let line = tree
                .lines()
                .find(|l| l.trim_start().starts_with(&format!("[e{id}] ")))
                .unwrap_or_else(|| panic!("{name}: no engine line e{id}"));
            if let Some([x, y, w, h]) = frame(line).filter(|_| !in_menu) {
                assert!(
                    x < width && y < height && x + w > 0.0 && y + h > 0.0,
                    "{name}: offscreen {line}"
                );
            }
        }
    }
}

#[test]
fn the_focused_element_is_listed_or_not_claimed() {
    let unnamed = "[e0] Window \"W\" @(0,0 300x200)\n\
        \x20 [e1] Button @(10,10 50x20) actions=press focused\n";
    assert!(
        seen(unnamed).1.contains("focus:e1\n[e1*]\n"),
        "{}",
        seen(unnamed).1
    );
    let offscreen = "[e0] Window \"W\" @(0,0 300x200)\n\
        \x20 [e1] Button \"Below\" @(10,900 50x20) actions=press focused\n";
    assert!(
        seen(offscreen).1.contains("focus:-\n"),
        "{}",
        seen(offscreen).1
    );
}

/// The engine does not read into the off-screen rows of a long list. On the
/// captured Mail window that changes nothing the model is told.
#[test]
fn offscreen_rows_need_no_contents() {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/large");
    let tree = std::fs::read_to_string(dir.join("mail.txt")).unwrap();
    let depth = |line: &str| line.len() - line.trim_start().len();
    let below = |line: &str| {
        line.rsplit_once(" @(")
            .and_then(|(_, f)| f.split_once(',')?.1.split(' ').next()?.parse::<f64>().ok())
            .is_some_and(|y| y > 900.0)
    };
    let mut bare = String::new();
    let (mut row, mut inside, mut cut) = (None, false, 0);
    for line in tree.lines() {
        // Custom action names run on over further lines of their element.
        if line.trim_start().starts_with("[e") {
            inside = row.is_some_and(|d| depth(line) > d);
            if inside {
                cut += 1;
            } else {
                row = (line.trim_start().split(' ').nth(1) == Some("Row") && below(line))
                    .then(|| depth(line));
            }
        }
        if !inside {
            bare.push_str(line);
            bare.push('\n');
        }
    }
    assert!(cut > 500, "only {cut} elements cut");
    // Ids are numbered over the lines read, so they differ.
    let unnumbered = |digest: String| {
        let mut parts = digest.split('e');
        let mut out = parts.next().unwrap().to_string();
        for part in parts {
            out.push('e');
            out.push_str(part.trim_start_matches(|c: char| c.is_ascii_digit()));
        }
        out
    };
    assert_eq!(unnumbered(seen(&bare).1), unnumbered(seen(&tree).1));
}
