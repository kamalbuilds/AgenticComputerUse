//! What the model sees of a window: a capped digest of the engine's
//! `get_ui_tree` text, the delta after a step, and the handle table that maps
//! the digest's ids back to the engine's.

use std::collections::hash_map::DefaultHasher;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fmt;
use std::hash::{Hash, Hasher};

pub const CAP_TOKENS: usize = 900;
/// A longer delta is replaced by a full digest.
const DELTA_CAP_TOKENS: usize = 300;
const FULL_EVERY: u32 = 8;
const LIST_ROWS: usize = 12;
const NAME_CHARS: usize = 40;
const VALUE_CHARS: usize = 60;
/// Room kept for the header and the tail line, whose app, title and numbers
/// are all bounded. Fixed, so a delta cuts the same items the full digest did.
const FRAME_CHARS: usize = 170;
/// Vertical centres this close share a row.
const SAME_LINE: f64 = 8.0;

const OVERLAYS: &[&str] = &["Menu", "Sheet", "Popover", "Dialog", "Alert"];
const LISTS: &[&str] = &["List", "Table", "Outline", "CollectionView"];
const FIELDS: &[&str] = &[
    "TextField",
    "TextArea",
    "ComboBox",
    "SearchField",
    "EditText",
    "AutoCompleteTextView",
];
const TEXTS: &[&str] = &["StaticText", "Heading", "TextView"];
const CONTROLS: &[&str] = &[
    "Button",
    "CheckBox",
    "RadioButton",
    "PopUpButton",
    "MenuButton",
    "MenuItem",
    "Slider",
    "Link",
    "Tab",
    "Switch",
];
/// Never listed themselves, only what is in them.
const CONTAINERS: &[&str] = &[
    "Window",
    "Application",
    "Group",
    "ScrollArea",
    "ScrollView",
    "SplitGroup",
    "Splitter",
    "Toolbar",
    "TabGroup",
    "Outline",
    "Table",
    "List",
    "CollectionView",
    "Tree",
    "Row",
    "Column",
    "WebArea",
    "WebView",
    "Menu",
    "Sheet",
    "Popover",
    "Dialog",
    "Alert",
    "ScrollBar",
    "Unknown",
    "LayoutArea",
];
const WINDOW_CHROME: &[&str] = &[
    "CloseButton",
    "MinimizeButton",
    "ZoomButton",
    "FullScreenButton",
];
const PRESSES: &[&str] = &["press", "confirm", "pick", "open", "increment", "decrement"];

/// The estimate the caps are written in: characters over 3.5.
pub fn tokens(text: &str) -> usize {
    (text.chars().count() * 2).div_ceil(7)
}

#[derive(Clone, Copy, PartialEq)]
struct Rect {
    x: f64,
    y: f64,
    w: f64,
    h: f64,
}

impl Rect {
    fn mid(&self) -> f64 {
        self.y + self.h / 2.0
    }

    fn overlap(&self, o: &Rect) -> Rect {
        let (x, y) = (self.x.max(o.x), self.y.max(o.y));
        Rect {
            x,
            y,
            w: (self.x + self.w).min(o.x + o.w) - x,
            h: (self.y + self.h).min(o.y + o.h) - y,
        }
    }

    fn empty(&self) -> bool {
        self.w <= 0.0 || self.h <= 0.0
    }
}

/// Same line, similar height, horizontally overlapping: a readout that grew is
/// still in place, the button beside it is not.
fn rough(a: Option<Rect>, b: Option<Rect>) -> bool {
    match (a, b) {
        (Some(a), Some(b)) => {
            (a.mid() - b.mid()).abs() <= a.h.min(b.h) / 2.0
                && (a.h - b.h).abs() <= SAME_LINE
                && a.x < b.x + b.w
                && b.x < a.x + a.w
        }
        (None, None) => true,
        _ => false,
    }
}

#[derive(Default)]
struct Node {
    id: String,
    parent: Option<usize>,
    role: String,
    /// Ancestor roles and its own, `Window/Toolbar/Button`.
    path: String,
    /// Title, else description, else the text inside an unnamed control.
    name: String,
    value: String,
    frame: Option<Rect>,
    presses: bool,
    disabled: bool,
    focused: bool,
    /// Text already shown as part of an ancestor.
    absorbed: bool,
}

/// An element line's id and the rest of it.
fn element(line: &str) -> Option<(usize, &str, &str)> {
    let text = line.trim_start_matches(' ');
    let (id, body) = text.strip_prefix('[')?.split_once("] ")?;
    let numbered = id
        .strip_prefix('e')
        .is_some_and(|d| !d.is_empty() && d.bytes().all(|b| b.is_ascii_digit()));
    (numbered || id == "root").then_some(((line.len() - text.len()) / 2, id, body))
}

/// Takes ` key="…"` off the front of `rest`, keeping the printer's escapes.
fn quoted<'a>(rest: &mut &'a str, key: &str) -> Option<&'a str> {
    let text = rest.strip_prefix(key)?.strip_prefix('"')?;
    let bytes = text.as_bytes();
    let end = (0..bytes.len()).find(|&i| bytes[i] == b'"' && (i == 0 || bytes[i - 1] != b'\\'))?;
    *rest = &text[end + 1..];
    Some(&text[..end])
}

fn visible_text(s: &str) -> String {
    s.chars()
        .filter(|c| {
            !matches!(c, '\u{ad}' | '\u{200b}'..='\u{200f}' | '\u{202a}'..='\u{202e}'
                | '\u{2060}'..='\u{2064}' | '\u{2066}'..='\u{2069}' | '\u{feff}')
        })
        .collect::<String>()
        .trim()
        .to_string()
}

fn node(id: &str, body: &str) -> Node {
    let mut n = Node {
        id: id.to_string(),
        ..Node::default()
    };
    let mut body = body;
    if let Some(rest) = body.strip_suffix(" focused") {
        (n.focused, body) = (true, rest);
    }
    if let Some(rest) = body.strip_suffix(" disabled") {
        (n.disabled, body) = (true, rest);
    }
    let split = body.find(' ').unwrap_or(body.len());
    n.role = body[..split].to_string();
    let mut rest = &body[split..];
    let name = quoted(&mut rest, " ");
    let value = quoted(&mut rest, " value=");
    let desc = quoted(&mut rest, " desc=");
    n.name = visible_text(name.or(desc).unwrap_or_default());
    n.value = visible_text(value.unwrap_or_default());
    if let Some((frame, after)) = rest.strip_prefix(" @(").and_then(|r| r.split_once(')')) {
        let v: Vec<f64> = frame
            .split([',', ' ', 'x'])
            .filter_map(|p| p.parse().ok())
            .collect();
        if let [x, y, w, h] = v[..] {
            n.frame = Some(Rect { x, y, w, h });
        }
        rest = after;
    }
    if let Some(actions) = rest.strip_prefix(" actions=") {
        // Custom actions run over several lines; only the plain ones matter.
        n.presses = actions.split([',', '\n']).any(|a| PRESSES.contains(&a));
    }
    n
}

fn parse(tree: &str) -> Vec<Node> {
    let mut lines: Vec<(usize, &str, String)> = Vec::new();
    for line in tree.lines() {
        match element(line) {
            Some((depth, id, body)) => lines.push((depth, id, body.to_string())),
            None => {
                if let Some(last) = lines.last_mut() {
                    last.2.push('\n');
                    last.2.push_str(line);
                }
            }
        }
    }
    let mut nodes: Vec<Node> = Vec::with_capacity(lines.len());
    let mut stack: Vec<(usize, usize)> = Vec::new();
    for (depth, id, body) in lines {
        let mut n = node(id, &body);
        while stack.last().is_some_and(|&(d, _)| d >= depth) {
            stack.pop();
        }
        n.parent = stack.last().map(|&(_, i)| i);
        n.path = match n.parent {
            Some(p) => format!("{}/{}", nodes[p].path, n.role),
            None => n.role.clone(),
        };
        stack.push((depth, nodes.len()));
        nodes.push(n);
    }
    absorb(&mut nodes);
    nodes
}

/// Names cells and unnamed controls after the text inside them, so a list row
/// is one item and keeps its handle by what it says when the list scrolls.
fn absorb(nodes: &mut [Node]) {
    let has_cells: HashSet<usize> = nodes
        .iter()
        .filter(|n| n.role == "Cell")
        .filter_map(|n| n.parent)
        .collect();
    let holds: Vec<bool> = nodes
        .iter()
        .enumerate()
        .map(|(i, n)| match n.role.as_str() {
            "Cell" => true,
            "Row" => !has_cells.contains(&i),
            r => !CONTAINERS.contains(&r) && !FIELDS.contains(&r) && (n.presses || r == "Button"),
        })
        .collect();
    let unnamed: Vec<bool> = nodes.iter().map(|n| n.name.is_empty()).collect();
    for i in 0..nodes.len() {
        let text = TEXTS.contains(&nodes[i].role.as_str());
        if !(text || nodes[i].role == "Image") || nodes[i].presses {
            continue;
        }
        let mut up = nodes[i].parent;
        while let Some(p) = up {
            if holds[p] {
                if text && unnamed[p] {
                    let words = nodes[i].name.clone();
                    let name = &mut nodes[p].name;
                    if !name.is_empty() && !words.is_empty() {
                        name.push(' ');
                    }
                    name.push_str(&words);
                    nodes[i].absorbed = true;
                } else {
                    nodes[i].absorbed = !text || nodes[p].name.contains(&nodes[i].name);
                }
                break;
            }
            up = nodes[p].parent;
        }
    }
}

fn secure(n: &Node) -> bool {
    n.role.contains("Secure")
        || n.role.contains("Password")
        || (!n.value.is_empty() && n.value.chars().all(|c| matches!(c, '•' | '●')))
}

/// The focused field, else the only focused element. Some apps mark every
/// sidebar cell focused, which says nothing.
fn focus_of(nodes: &[Node]) -> Option<usize> {
    let focused: Vec<usize> = (0..nodes.len())
        .filter(|&i| {
            let n = &nodes[i];
            n.focused && !n.absorbed && !CONTAINERS.contains(&n.role.as_str())
        })
        .collect();
    let field = focused
        .iter()
        .find(|&&i| FIELDS.contains(&nodes[i].role.as_str()));
    field
        .copied()
        .or_else(|| (focused.len() == 1).then(|| focused[0]))
}

fn clip(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        return s.to_string();
    }
    let cut: String = s.chars().take(max - 1).collect();
    format!("{}…", cut.trim_end_matches('\\'))
}

/// What a handle was bound to at the last digest.
struct Entry {
    handle: u32,
    role: String,
    path: String,
    name: String,
    frame: Option<Rect>,
}

/// Pairs old entries with new nodes, strongest evidence first. A node is taken
/// by name before place, so rows that shifted are never renamed into each
/// other.
fn assign(old: &[Entry], new: &[Node]) -> Vec<Option<usize>> {
    let mut of_new: Vec<Option<usize>> = vec![None; new.len()];
    let mut taken = vec![false; old.len()];
    let kind = |o: &Entry, n: &Node| o.role == n.role && o.path == n.path;

    for (i, n) in new.iter().enumerate() {
        let same = (0..old.len()).find(|&j| {
            !taken[j] && kind(&old[j], n) && old[j].name == n.name && old[j].frame == n.frame
        });
        if let Some(j) = same {
            (of_new[i], taken[j]) = (Some(j), true);
        }
    }
    for pass in 0..3 {
        let fits = |j: usize, i: usize, taken: &[bool]| {
            let (o, n) = (&old[j], &new[i]);
            kind(o, n)
                && match pass {
                    0 => o.name == n.name && rough(o.frame, n.frame),
                    1 => !n.name.is_empty() && o.name == n.name,
                    // Renamed in place, unless the new name is another
                    // element's that has not been placed yet.
                    _ => {
                        rough(o.frame, n.frame)
                            && (n.name.is_empty()
                                || !(0..old.len()).any(|k| {
                                    k != j && !taken[k] && kind(&old[k], n) && old[k].name == n.name
                                }))
                    }
                }
        };
        let open: Vec<usize> = (0..new.len()).filter(|&i| of_new[i].is_none()).collect();
        let free: Vec<usize> = (0..old.len()).filter(|&j| !taken[j]).collect();
        let mut pairs = Vec::new();
        for &i in &open {
            let mut olds = free.iter().filter(|&&j| fits(j, i, &taken));
            if let (Some(&j), None) = (olds.next(), olds.next()) {
                if open.iter().filter(|&&k| fits(j, k, &taken)).count() == 1 {
                    pairs.push((i, j));
                }
            }
        }
        for (i, j) in pairs {
            (of_new[i], taken[j]) = (Some(j), true);
        }
    }
    of_new
}

/// Why a handle cannot be acted on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Refusal {
    Missing,
    Ambiguous,
    RoleChanged,
}

impl fmt::Display for Refusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Refusal::Missing => "missing",
            Refusal::Ambiguous => "ambiguous",
            Refusal::RoleChanged => "role changed",
        })
    }
}

/// What the tree text does not say.
#[derive(Clone, Copy)]
pub struct Context<'a> {
    pub app: &'a str,
    /// The window's id, `w1`.
    pub window: &'a str,
    /// Whether policy asks before pressing something of this name.
    pub gated: fn(&str) -> bool,
}

/// One thing the digest can show: a node, or the line of a collapsed list.
struct Item {
    handle: u32,
    /// Printed as is for a list line.
    entry: String,
    list: bool,
    rank: u8,
    overlay: bool,
    frame: Option<Rect>,
    name: String,
    value: String,
    flags: String,
    hash: u64,
}

struct Known {
    hash: u64,
    name: String,
    value: String,
}

struct View {
    title: String,
    size: (f64, f64),
    focus: Option<u32>,
    modal: bool,
    items: Vec<Item>,
}

fn row_hash(role: &str, name: &str, value: &str, flags: &str) -> u64 {
    let mut h = DefaultHasher::new();
    (role, name, value, flags).hash(&mut h);
    h.finish()
}

/// Collapses long lists. Returns the nodes hidden by that and, per list, its
/// line's text.
fn collapse(
    nodes: &[Node],
    handles: &[u32],
    visible: &[bool],
    focus: Option<usize>,
) -> (Vec<bool>, HashMap<usize, String>) {
    let mut hidden = vec![false; nodes.len()];
    let mut lines = HashMap::new();
    let mut rows: BTreeMap<usize, Vec<usize>> = BTreeMap::new();
    for (i, n) in nodes.iter().enumerate() {
        let Some(p) = n.parent else { continue };
        let parent = nodes[p].role.as_str();
        let row =
            parent == "List" || matches!(n.role.as_str(), "Row" | "Cell" | "ListItem" | "TreeItem");
        if LISTS.contains(&parent) && row {
            rows.entry(p).or_default().push(i);
        }
    }
    let mut chain = HashSet::new();
    let mut up = focus;
    while let Some(i) = up {
        chain.insert(i);
        up = nodes[i].parent;
    }
    // A row is on screen when anything in it is. Children follow parents.
    let mut seen = visible.to_vec();
    for i in (0..nodes.len()).rev() {
        if let Some(p) = nodes[i].parent {
            seen[p] |= seen[i];
        }
    }
    for (list, rows) in rows {
        if rows.len() <= LIST_ROWS {
            continue;
        }
        let on: Vec<usize> = rows.iter().copied().filter(|&r| seen[r]).collect();
        let at = on.iter().position(|r| chain.contains(r)).unwrap_or(0);
        let start = at
            .saturating_sub(LIST_ROWS / 2)
            .min(on.len().saturating_sub(LIST_ROWS));
        let shown: HashSet<usize> = on.iter().copied().skip(start).take(LIST_ROWS).collect();
        for &r in &rows {
            hidden[r] = !shown.contains(&r);
        }
        if !shown.is_empty() {
            let name = match nodes[list].name.as_str() {
                "" => String::new(),
                n => format!(" \"{}\"", clip(n, NAME_CHARS)),
            };
            lines.insert(
                list,
                format!(
                    "list e{}{name} {} rows, showing {} around selection",
                    handles[list],
                    rows.len(),
                    shown.len()
                ),
            );
        }
    }
    // Parents come first, so one pass reaches every descendant.
    for i in 0..nodes.len() {
        if nodes[i].parent.is_some_and(|p| hidden[p]) {
            hidden[i] = true;
        }
    }
    (hidden, lines)
}

fn view(cx: &Context, nodes: &[Node], handles: &[u32]) -> View {
    let root = nodes.iter().find(|n| n.frame.is_some());
    let window = root.and_then(|n| n.frame);
    let focus = focus_of(nodes);

    let mut clips: Vec<Option<Rect>> = Vec::with_capacity(nodes.len());
    let mut overlay = vec![false; nodes.len()];
    let mut menubar = vec![false; nodes.len()];
    let mut private = vec![false; nodes.len()];
    let mut visible = vec![false; nodes.len()];
    for (i, n) in nodes.iter().enumerate() {
        let up = n.parent;
        overlay[i] = OVERLAYS.contains(&n.role.as_str()) || up.is_some_and(|p| overlay[p]);
        menubar[i] = n.role.starts_with("MenuBar") || up.is_some_and(|p| menubar[p]);
        private[i] = secure(n) || up.is_some_and(|p| private[p]);
        let mut area = up.map_or(window, |p| clips[p]);
        // A menu may hang outside its window.
        visible[i] = match (n.frame, area) {
            (Some(f), _) if overlay[i] => !f.empty(),
            (Some(f), Some(a)) => !f.overlap(&a).empty(),
            (Some(f), None) => !f.empty(),
            (None, _) => true,
        };
        if matches!(n.role.as_str(), "ScrollArea" | "ScrollView") {
            if let Some(f) = n.frame {
                area = Some(area.map_or(f, |a| a.overlap(&f)));
            }
        }
        clips.push(area);
    }
    let (hidden, lists) = collapse(nodes, handles, &visible, focus);

    let mut items = Vec::new();
    let mut modal = false;
    for (i, n) in nodes.iter().enumerate() {
        if menubar[i] || private[i] {
            continue;
        }
        modal |= OVERLAYS.contains(&n.role.as_str());
        if let Some(line) = lists.get(&i).filter(|_| !hidden[i]) {
            items.push(Item {
                handle: handles[i],
                entry: line.clone(),
                list: true,
                // Cheap, and the only way to reach the rows that are cut.
                rank: 2,
                overlay: overlay[i],
                frame: n.frame,
                name: String::new(),
                value: String::new(),
                flags: String::new(),
                hash: row_hash("list", line, "", ""),
            });
            continue;
        }
        let role = n.role.as_str();
        let field = FIELDS.contains(&role);
        let chrome = WINDOW_CHROME.contains(&n.name.as_str());
        let unnamed = n.name.is_empty() && n.value.is_empty() && !field && focus != Some(i);
        if !visible[i] || hidden[i] || n.absorbed || CONTAINERS.contains(&role) || chrome || unnamed
        {
            continue;
        }
        let text = TEXTS.contains(&role) && !n.presses;
        let actionable = n.presses || CONTROLS.contains(&role) || role == "Cell";
        let name = clip(&n.name, NAME_CHARS);
        let value = clip(&n.value, VALUE_CHARS);
        let mut flags = String::new();
        if focus == Some(i) {
            flags.push('*');
        }
        if actionable && (cx.gated)(&n.name) {
            flags.push('!');
        }
        if n.disabled {
            flags.push('-');
        }
        let mut entry = format!("[e{}{flags}]", handles[i]);
        match role {
            "Button" => {}
            "StaticText" => entry.push_str(" Text"),
            _ => {
                entry.push(' ');
                entry.push_str(role);
            }
        }
        if !name.is_empty() {
            entry.push_str(&format!(" \"{name}\""));
        }
        if field || !value.is_empty() {
            entry.push_str(&format!(" =\"{value}\""));
        }
        let rank = match () {
            _ if focus == Some(i) => 0,
            _ if overlay[i] => 2,
            _ if field || text => 4,
            _ if actionable => 3,
            _ => 5,
        };
        items.push(Item {
            handle: handles[i],
            entry,
            list: false,
            rank,
            overlay: overlay[i],
            frame: n.frame,
            hash: row_hash(role, &name, &value, &flags),
            name,
            value,
            flags,
        });
    }
    // Everything sharing the focused element's row comes with it.
    if let Some(mid) = items
        .iter()
        .find(|t| t.rank == 0)
        .and_then(|t| t.frame)
        .map(|f| f.mid())
    {
        for t in &mut items {
            if t.rank > 0 && !t.list && t.frame.is_some_and(|f| (f.mid() - mid).abs() <= SAME_LINE)
            {
                t.rank = 1;
            }
        }
    }
    View {
        title: clip(root.map_or("", |n| n.name.as_str()), NAME_CHARS),
        size: window.map_or((0.0, 0.0), |f| (f.w, f.h)),
        focus: focus
            .map(|i| handles[i])
            .filter(|&h| items.iter().any(|t| t.handle == h)),
        modal,
        items,
    }
}

/// Top to bottom, then left to right; an open overlay comes first.
fn reading_order(a: &Item, b: &Item) -> std::cmp::Ordering {
    let at = |t: &Item| t.frame.map_or((f64::MAX, 0.0), |f| (f.mid(), f.x));
    let (a_at, b_at) = (at(a), at(b));
    b.overlay
        .cmp(&a.overlay)
        .then(a_at.0.total_cmp(&b_at.0))
        .then(a_at.1.total_cmp(&b_at.1))
}

/// The items that fit under the cap, best ranked first, and how many did not.
fn select(view: &View) -> (Vec<&Item>, usize) {
    let mut ranked: Vec<&Item> = view.items.iter().collect();
    ranked.sort_by(|a, b| a.rank.cmp(&b.rank).then_with(|| reading_order(a, b)));
    let mut used = FRAME_CHARS;
    let budget = CAP_TOKENS * 7 / 2;
    let mut fit = 0;
    for item in &ranked {
        // A separator and, at worst, a new "row ".
        used += item.entry.chars().count() + 5;
        if used > budget {
            break;
        }
        fit += 1;
    }
    let more = ranked.split_off(fit).iter().filter(|t| !t.list).count();
    (ranked, more)
}

fn lines(mut items: Vec<&Item>) -> String {
    items.sort_by(|a, b| reading_order(a, b));
    let mut rows: Vec<Vec<&Item>> = Vec::new();
    for item in items {
        let joins = rows.last().is_some_and(|row| {
            let first = row[0];
            !item.list
                && !first.list
                && item.overlay == first.overlay
                && matches!((item.frame, first.frame),
                    (Some(a), Some(b)) if (a.mid() - b.mid()).abs() <= SAME_LINE)
        });
        match rows.last_mut() {
            Some(row) if joins => row.push(item),
            _ => rows.push(vec![item]),
        }
    }
    let mut out = String::new();
    for mut row in rows {
        row.sort_by(|a, b| {
            let x = |t: &Item| t.frame.map_or(0.0, |f| f.x);
            x(a).total_cmp(&x(b))
        });
        if row.len() > 1 {
            out.push_str("row ");
        }
        let entries: Vec<&str> = row.iter().map(|t| t.entry.as_str()).collect();
        out.push_str(&entries.join(" "));
        out.push('\n');
    }
    out
}

/// One window's handles and what the model has been told about it.
#[derive(Default)]
pub struct Table {
    entries: Vec<Entry>,
    next: u32,
    version: u32,
    full_at: u32,
    of: (String, String),
    modal: bool,
    known: BTreeMap<u32, Known>,
}

impl Table {
    /// Rebinds handles to a fresh tree; a node nothing claims gets a new one.
    fn bind(&mut self, nodes: &[Node]) -> Vec<u32> {
        let found = assign(&self.entries, nodes);
        let handles: Vec<u32> = found
            .iter()
            .map(|j| match j {
                Some(j) => self.entries[*j].handle,
                None => {
                    self.next += 1;
                    self.next - 1
                }
            })
            .collect();
        self.entries = nodes
            .iter()
            .zip(&handles)
            .map(|(n, &handle)| Entry {
                handle,
                role: n.role.clone(),
                path: n.path.clone(),
                name: n.name.clone(),
                frame: n.frame,
            })
            .collect();
        handles
    }

    /// The whole digest, at most [`CAP_TOKENS`].
    pub fn full(&mut self, cx: &Context, tree: &str) -> String {
        let nodes = parse(tree);
        let handles = self.bind(&nodes);
        let view = view(cx, &nodes, &handles);
        self.version += 1;
        self.emit_full(cx, &view)
    }

    fn emit_full(&mut self, cx: &Context, view: &View) -> String {
        let focus = view.focus.map_or("-".to_string(), |h| format!("e{h}"));
        let header = format!(
            "v{} {} \"{}\" {} {:.0}x{:.0} focus:{focus}\n",
            self.version,
            clip(cx.app, NAME_CHARS),
            view.title,
            cx.window,
            view.size.0,
            view.size.1
        );
        let (chosen, more) = select(view);
        self.full_at = self.version;
        self.of = (cx.app.to_string(), cx.window.to_string());
        self.modal = view.modal;
        self.known = chosen.iter().map(|t| (t.handle, known(t))).collect();
        format!("{header}{}more:{more} pixels:no\n", lines(chosen))
    }

    /// What changed since the model last looked, after `step` ("click e23:
    /// ok"); the whole digest when a delta would mislead or cost too much.
    pub fn after(&mut self, cx: &Context, tree: &str, step: &str) -> String {
        let nodes = parse(tree);
        let handles = self.bind(&nodes);
        let view = view(cx, &nodes, &handles);
        self.version += 1;
        if self.version == 1
            || self.of.0 != cx.app
            || self.of.1 != cx.window
            || view.modal != self.modal
            || self.version - self.full_at >= FULL_EVERY
        {
            return self.emit_full(cx, &view);
        }

        let now: HashMap<u32, &Item> = view.items.iter().map(|t| (t.handle, t)).collect();
        let (chosen, _) = select(&view);
        let mut out = String::new();
        let mut changed = Vec::new();
        let mut gone = Vec::new();
        for (&handle, was) in &self.known {
            let Some(item) = now.get(&handle) else {
                gone.push(handle);
                continue;
            };
            if item.hash == was.hash {
                continue;
            }
            changed.push(handle);
            if item.list {
                out.push_str(&format!("~ {}\n", item.entry));
                continue;
            }
            let shown = match (item.name != was.name, item.value != was.value) {
                (true, true) => format!("\"{}\" =\"{}\"", item.name, item.value),
                (false, true) => format!("\"{}\"", item.value),
                _ => format!("\"{}\"", item.name),
            };
            out.push_str(&format!("~ e{handle}{} {shown}\n", item.flags));
        }
        let added: Vec<&Item> = chosen
            .into_iter()
            .filter(|t| !self.known.contains_key(&t.handle))
            .collect();
        let count = changed.len() + gone.len() + added.len();
        for item in &added {
            out.push_str(&format!("+ {}\n", item.entry));
        }
        for handle in &gone {
            out.push_str(&format!("- e{handle}\n"));
        }
        let text = format!("v{} after {step}\n{out}", self.version);
        // Over 40% of what the model knows.
        if count * 5 > self.known.len() * 2 || tokens(&text) > DELTA_CAP_TOKENS {
            return self.emit_full(cx, &view);
        }
        for handle in gone {
            self.known.remove(&handle);
        }
        for handle in changed {
            self.known.insert(handle, known(now[&handle]));
        }
        for item in added {
            self.known.insert(item.handle, known(item));
        }
        text
    }

    /// The engine id `handle` has in a tree read just now. Refuses rather than
    /// pick a similar element.
    pub fn resolve(&self, handle: &str, tree: &str) -> Result<String, Refusal> {
        let number: u32 = handle
            .strip_prefix('e')
            .and_then(|d| d.parse().ok())
            .ok_or(Refusal::Missing)?;
        let j = self
            .entries
            .iter()
            .position(|e| e.handle == number)
            .ok_or(Refusal::Missing)?;
        let was = &self.entries[j];
        let nodes = parse(tree);
        let same = |a: &Node, b: &Node| {
            a.role == b.role && a.path == b.path && a.name == b.name && a.frame == b.frame
        };
        if let Some(i) = assign(&self.entries, &nodes)
            .iter()
            .position(|&found| found == Some(j))
        {
            let twins = nodes.iter().filter(|n| same(n, &nodes[i])).count();
            return if twins > 1 {
                Err(Refusal::Ambiguous)
            } else {
                Ok(nodes[i].id.clone())
            };
        }
        let parent = |path: &str| path.rsplit_once('/').map(|p| p.0.to_string());
        let alike = nodes
            .iter()
            .filter(|n| {
                n.role == was.role
                    && n.path == was.path
                    && (rough(was.frame, n.frame) || (!was.name.is_empty() && n.name == was.name))
            })
            .count();
        let replaced = nodes.iter().any(|n| {
            n.role != was.role
                && was.frame.is_some()
                && rough(was.frame, n.frame)
                && parent(&n.path) == parent(&was.path)
        });
        Err(match alike {
            2.. => Refusal::Ambiguous,
            _ if replaced => Refusal::RoleChanged,
            _ => Refusal::Missing,
        })
    }
}

fn known(item: &Item) -> Known {
    Known {
        hash: item.hash,
        name: item.name.clone(),
        value: item.value.clone(),
    }
}
