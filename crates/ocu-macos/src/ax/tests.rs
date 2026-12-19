use std::cell::{Cell, RefCell};
use std::rc::Rc;

use super::*;
use objc2_core_foundation::Type;

#[derive(Default)]
struct Spec {
    role: &'static str,
    subrole: Option<&'static str>,
    value: Option<&'static str>,
    frame: (f64, f64, f64, f64),
    focused: bool,
    selected: bool,
    children: Vec<Fake>,
}

/// An element that counts the round trips made to it.
#[derive(Clone)]
struct Fake(Rc<(Spec, Rc<Cell<usize>>)>);

impl Fake {
    fn new(spec: Spec, calls: &Rc<Cell<usize>>) -> Self {
        Self(Rc::new((spec, calls.clone())))
    }
}

impl Source for Fake {
    fn read(&self) -> Attrs<Self> {
        let (s, calls) = &*self.0;
        calls.set(calls.get() + 1);
        let (x, y, width, height) = s.frame;
        Attrs {
            role: Some(s.role.into()),
            subrole: s.subrole.map(Into::into),
            title: None,
            description: None,
            label: None,
            value: s.value.map(Into::into),
            placeholder: None,
            position: Some(CGPoint { x, y }),
            size: Some(CGSize { width, height }),
            enabled: None,
            focused: s.focused,
            selected: s.selected,
            children: s.children.clone(),
        }
    }

    fn action_names(&self) -> Vec<String> {
        let calls = &self.0 .1;
        calls.set(calls.get() + 1);
        vec!["AXPress".into()]
    }
}

/// A window with one scroll area showing y 0..400, holding `kind` with
/// `rows` rows of 20 points, each with a text in it. `edit` changes a row.
fn window(
    calls: &Rc<Cell<usize>>,
    kind: &'static str,
    rows: usize,
    edit: impl Fn(usize, &mut Spec),
) -> Fake {
    let rows = (0..rows)
        .map(|i| {
            let y = i as f64 * 20.0;
            let text = Spec {
                role: "AXStaticText",
                value: Some("words"),
                frame: (0.0, y, 100.0, 20.0),
                ..Spec::default()
            };
            let mut row = Spec {
                role: "AXRow",
                frame: (0.0, y, 300.0, 20.0),
                children: vec![Fake::new(text, calls)],
                ..Spec::default()
            };
            edit(i, &mut row);
            Fake::new(row, calls)
        })
        .collect();
    let holding = |role, height, children| {
        let spec = Spec {
            role,
            frame: (0.0, 0.0, 300.0, height),
            children,
            ..Spec::default()
        };
        Fake::new(spec, calls)
    };
    let list = holding(kind, 4000.0, rows);
    let scroll = holding("AXScrollArea", 400.0, vec![list]);
    holding("AXWindow", 400.0, vec![scroll])
}

fn read(root: &Fake) -> UiNode {
    tree(
        root,
        CGPoint { x: 0.0, y: 0.0 },
        &TreeOptions::default(),
        &mut Vec::new(),
    )
}

/// The numbers of the rows whose contents were read.
fn filled(tree: &UiNode) -> Vec<usize> {
    let rows = &tree.children[0].children[0].children;
    (0..rows.len())
        .filter(|&i| !rows[i].children.is_empty())
        .collect()
}

#[test]
fn an_element_costs_two_round_trips() {
    let calls = Rc::default();
    let tree = read(&window(&calls, "AXTable", 10, |_, _| {}));
    // Window, scroll area, table, ten rows, ten texts.
    assert_eq!(calls.get(), 2 * 23);
    assert_eq!(tree.render().lines().count(), 23);
}

#[test]
fn a_long_list_keeps_offscreen_rows_without_reading_into_them() {
    let calls = Rc::default();
    let tree = read(&window(&calls, "AXTable", 100, |_, _| {}));
    assert_eq!(tree.children[0].children[0].children.len(), 100);
    assert_eq!(filled(&tree), (0..20).collect::<Vec<_>>());
    assert_eq!(calls.get(), 2 * (3 + 100 + 20));
}

#[test]
fn selected_and_focused_rows_are_read_wherever_they_are() {
    let tree = read(&window(&Rc::default(), "AXOutline", 100, |i, row| {
        row.selected = i == 70;
        row.focused = i == 80;
    }));
    let mut want: Vec<usize> = (0..20).collect();
    want.extend([70, 80]);
    assert_eq!(filled(&tree), want);
}

#[test]
fn short_lists_and_web_pages_are_read_whole() {
    let short = read(&window(&Rc::default(), "AXTable", LONG_LIST, |_, _| {}));
    assert_eq!(filled(&short).len(), LONG_LIST);
    let calls = Rc::default();
    let web = Spec {
        role: "AXWebArea",
        frame: (0.0, 0.0, 300.0, 400.0),
        children: vec![window(&calls, "AXTable", 100, |_, _| {})],
        ..Spec::default()
    };
    let page = read(&Fake::new(web, &calls));
    assert_eq!(filled(&page.children[0]).len(), 100);
}

#[test]
fn a_secure_field_never_prints_its_value() {
    let field = Spec {
        role: "AXTextField",
        subrole: Some("AXSecureTextField"),
        value: Some("hunter2"),
        ..Spec::default()
    };
    let out = read(&Fake::new(field, &Rc::default())).render();
    assert!(out.contains("SecureTextField"), "{out}");
    assert!(!out.contains("hunter2"), "{out}");
}

/// The shapes `AXUIElementCopyMultipleAttributeValues` answers with: values
/// in the order asked, an error `AXValue` where there is none.
#[test]
fn a_batched_answer_decodes_in_order() {
    let value = |ty: AXValueType, ptr: *const c_void| -> CFRetained<CFType> {
        let v = unsafe { AXValue::new(ty, NonNull::new(ptr.cast_mut()).unwrap()) }.unwrap();
        v.into()
    };
    let text = |s: &str| -> CFRetained<CFType> { cfstr(s).into() };
    let missing = || {
        let err = AXError::NoValue;
        value(AXValueType::AXError, (&raw const err).cast())
    };
    let point = CGPoint { x: 3.0, y: 4.0 };
    let size = CGSize {
        width: 5.0,
        height: 6.0,
    };
    let yes = || -> CFRetained<CFType> { CFBoolean::new(true).retain().into() };
    let answer = vec![
        text("AXButton"),
        missing(),
        text("Send"),
        missing(),
        missing(),
        CFNumber::new_i64(1).into(),
        missing(),
        value(AXValueType::CGPoint, (&raw const point).cast()),
        value(AXValueType::CGSize, (&raw const size).cast()),
        yes(),
        missing(),
        yes(),
        missing(),
    ];
    assert_eq!(answer.len(), ATTRIBUTES.len());
    let a = decode(answer.into_iter().map(Some).collect());
    assert_eq!(a.role.as_deref(), Some("AXButton"));
    assert_eq!(a.subrole, None);
    assert_eq!(a.title.as_deref(), Some("Send"));
    assert_eq!(a.value.as_deref(), Some("1"));
    assert_eq!(a.position, Some(point));
    assert_eq!(a.size, Some(size));
    assert_eq!(
        (a.enabled, a.focused, a.selected),
        (Some(true), false, true)
    );
    assert!(a.children.is_empty());
}

struct Target {
    err: AXError,
    at: Option<CGPoint>,
    settable: bool,
    did: RefCell<Vec<&'static str>>,
}

impl Target {
    fn new(err: AXError) -> Self {
        Self {
            err,
            at: None,
            settable: false,
            did: RefCell::default(),
        }
    }

    fn run(&self) -> Result<()> {
        press(self, |_| {
            self.did.borrow_mut().push("click");
            Ok(())
        })
    }
}

impl Pressable for Target {
    fn press(&self) -> AXError {
        self.err
    }
    fn reachable(&self) -> Option<CGPoint> {
        self.at
    }
    fn focus_or_select(&self) -> bool {
        if self.settable {
            self.did.borrow_mut().push("focus");
        }
        self.settable
    }
    fn offered(&self) -> Vec<String> {
        vec!["AXShowMenu".into()]
    }
    fn role(&self) -> String {
        "AXRow".into()
    }
}

#[test]
fn an_unsupported_press_clicks_then_focuses_then_refuses() {
    let mut row = Target::new(AXError::ActionUnsupported);
    row.at = Some(CGPoint { x: 1.0, y: 1.0 });
    row.settable = true;
    row.run().unwrap();
    assert_eq!(*row.did.borrow(), ["click"]);

    let mut covered = Target::new(AXError::ActionUnsupported);
    covered.settable = true;
    covered.run().unwrap();
    assert_eq!(*covered.did.borrow(), ["focus"]);

    let refused = Target::new(AXError::ActionUnsupported).run().unwrap_err();
    let why = refused.to_string();
    assert!(why.contains("cannot click this Row"), "{why}");
    assert!(why.contains("AXShowMenu"), "{why}");
}

#[test]
fn a_press_that_worked_or_failed_otherwise_is_not_repeated() {
    let done = Target::new(AXError::Success);
    done.run().unwrap();
    assert!(done.did.borrow().is_empty());
    // The app may have taken this one: a click after it could act twice.
    let mut busy = Target::new(AXError::CannotComplete);
    busy.at = Some(CGPoint { x: 1.0, y: 1.0 });
    let why = busy.run().unwrap_err().to_string();
    assert!(why.contains("AXError -25204"), "{why}");
    assert!(busy.did.borrow().is_empty());
}

/// Runs the real batched call. No process has this id, so it needs no
/// Accessibility grant and has nothing to answer with.
#[test]
fn an_element_that_is_not_there_reads_as_empty() {
    let a = Element::application(i32::MAX).read();
    assert_eq!(a.role, None);
    assert!(a.children.is_empty());
}
