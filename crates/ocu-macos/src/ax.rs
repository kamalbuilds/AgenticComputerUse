//! The Accessibility API: reading an app's element tree, pressing and
//! setting elements, and finding which element sits under a point. All of
//! it works on apps in the background.

use std::ffi::c_void;
use std::ptr::NonNull;

use anyhow::{anyhow, bail, Result};
use objc2_application_services::{
    AXCopyMultipleAttributeOptions, AXError, AXUIElement, AXValue, AXValueType,
};
use objc2_core_foundation::{
    CFArray, CFBoolean, CFNumber, CFRetained, CFString, CFType, CGPoint, CGRect, CGSize,
};

use ocu_core::{Rect, TreeOptions, UiNode};

/// An element handle. AX handles are plain mach-port references, safe to
/// use from any thread.
#[derive(Clone)]
pub struct Element(pub CFRetained<AXUIElement>);

unsafe impl Send for Element {}

extern "C" {
    // Private but long-stable (yabai, Hammerspoon and friends rely on it):
    // the CGWindowID behind an AXWindow, the only link between the two.
    fn _AXUIElementGetWindow(element: &AXUIElement, out: *mut u32) -> AXError;
}

fn cfstr(s: &str) -> CFRetained<CFString> {
    CFString::from_str(s)
}

fn check(err: AXError, what: &str) -> Result<()> {
    if err == AXError::Success {
        Ok(())
    } else {
        bail!("{what} failed (AXError {})", err.0)
    }
}

impl Element {
    pub fn application(pid: i32) -> Self {
        let el = unsafe { AXUIElement::new_application(pid) };
        // A hung app must not hang us.
        unsafe { el.set_messaging_timeout(2.0) };
        Self(el)
    }

    pub fn attr(&self, name: &str) -> Option<CFRetained<CFType>> {
        let mut out: *const CFType = std::ptr::null();
        let err = unsafe {
            self.0
                .copy_attribute_value(&cfstr(name), NonNull::from(&mut out))
        };
        if err != AXError::Success || out.is_null() {
            return None;
        }
        Some(unsafe { CFRetained::from_raw(NonNull::new_unchecked(out as *mut CFType)) })
    }

    pub fn string(&self, name: &str) -> Option<String> {
        self.attr(name).and_then(|v| describe_value(&v))
    }

    pub fn bool(&self, name: &str) -> Option<bool> {
        self.attr(name)
            .and_then(|v| v.downcast_ref::<CFBoolean>().map(|b| b.as_bool()))
    }

    pub fn number(&self, name: &str) -> Option<i64> {
        self.attr(name)
            .and_then(|v| v.downcast_ref::<CFNumber>().and_then(|n| n.as_i64()))
    }

    pub fn elements(&self, name: &str) -> Vec<Element> {
        self.attr(name).map(elements_in).unwrap_or_default()
    }

    pub fn element(&self, name: &str) -> Option<Element> {
        self.attr(name)?.downcast::<AXUIElement>().ok().map(Element)
    }

    /// The element's frame in screen points (top-left origin).
    pub fn frame(&self) -> Option<CGRect> {
        let pos: CGPoint = ax_value(&*self.attr("AXPosition")?, AXValueType::CGPoint)?;
        let size: CGSize = ax_value(&*self.attr("AXSize")?, AXValueType::CGSize)?;
        Some(CGRect { origin: pos, size })
    }

    pub fn actions(&self) -> Vec<String> {
        let mut names: *const CFArray = std::ptr::null();
        let err = unsafe { self.0.copy_action_names(NonNull::from(&mut names)) };
        if err != AXError::Success || names.is_null() {
            return Vec::new();
        }
        let names: CFRetained<CFArray> =
            unsafe { CFRetained::from_raw(NonNull::new_unchecked(names as *mut _)) };
        let names: &CFArray<CFString> = unsafe { names.cast_unchecked() };
        names.iter().map(|s| s.to_string()).collect()
    }

    pub fn perform(&self, action: &str) -> Result<()> {
        check(unsafe { self.0.perform_action(&cfstr(action)) }, action)
    }

    pub fn set(&self, name: &str, value: &CFType) -> Result<()> {
        check(
            unsafe { self.0.set_attribute_value(&cfstr(name), value) },
            &format!("setting {name}"),
        )
    }

    pub fn settable(&self, name: &str) -> bool {
        let mut out: u8 = 0;
        let err = unsafe {
            self.0
                .is_attribute_settable(&cfstr(name), NonNull::from(&mut out).cast())
        };
        err == AXError::Success && out != 0
    }

    pub fn window_id(&self) -> Option<u32> {
        let mut id = 0u32;
        let err = unsafe { _AXUIElementGetWindow(&self.0, &mut id) };
        (err == AXError::Success && id != 0).then_some(id)
    }
}

fn elements_in(v: CFRetained<CFType>) -> Vec<Element> {
    if let Some(arr) = v.downcast_ref::<CFArray>() {
        let arr: &CFArray<CFType> = unsafe { arr.cast_unchecked() };
        arr.iter()
            .filter_map(|v| v.downcast::<AXUIElement>().ok().map(Element))
            .collect()
    } else {
        v.downcast::<AXUIElement>()
            .ok()
            .map(Element)
            .into_iter()
            .collect()
    }
}

fn ax_value<T: Default>(v: &CFType, ty: AXValueType) -> Option<T> {
    let v = v.downcast_ref::<AXValue>()?;
    let mut out = T::default();
    let ok = unsafe { v.value(ty, NonNull::from(&mut out).cast::<c_void>()) };
    ok.then_some(out)
}

/// A value attribute as text: strings as they are, numbers and booleans
/// spelled out. Other types (ranges, elements) are not worth showing.
fn describe_value(v: &CFType) -> Option<String> {
    if let Some(s) = v.downcast_ref::<CFString>() {
        return Some(s.to_string());
    }
    if let Some(b) = v.downcast_ref::<CFBoolean>() {
        return Some(b.as_bool().to_string());
    }
    if let Some(n) = v.downcast_ref::<CFNumber>() {
        if let Some(i) = n.as_i64() {
            return Some(i.to_string());
        }
        return n.as_f64().map(|f| format!("{f}"));
    }
    None
}

/// Finds the AX window behind a CGWindowID, or the focused/main window.
pub fn window_element(pid: i32, window_id: Option<u32>) -> Result<Element> {
    let app = Element::application(pid);
    let windows = app.elements("AXWindows");
    if let Some(id) = window_id {
        if let Some(w) = windows.iter().find(|w| w.window_id() == Some(id)) {
            return Ok(w.clone());
        }
        // A sheet (an open panel) has a window of its own but is listed
        // only among its parent window's children.
        let sheet = windows.iter().find_map(|w| {
            w.elements("AXChildren").into_iter().find(|c| {
                c.string("AXRole").as_deref() == Some("AXSheet") && c.window_id() == Some(id)
            })
        });
        if let Some(sheet) = sheet {
            return Ok(sheet);
        }
        bail!("no accessible window {id} (is Accessibility permission granted?)");
    }
    app.element("AXFocusedWindow")
        .or_else(|| app.element("AXMainWindow"))
        .or_else(|| windows.into_iter().next())
        .ok_or_else(|| {
            anyhow!("the app exposes no accessible windows (is Accessibility permission granted?)")
        })
}

/// The deepest element of app `pid` under a screen point.
pub fn element_at(pid: i32, at: CGPoint) -> Option<Element> {
    let app = Element::application(pid);
    let mut out: *const AXUIElement = std::ptr::null();
    let err = unsafe {
        app.0
            .copy_element_at_position(at.x as f32, at.y as f32, NonNull::from(&mut out))
    };
    if err != AXError::Success || out.is_null() {
        return None;
    }
    Some(Element(unsafe {
        CFRetained::from_raw(NonNull::new_unchecked(out as *mut AXUIElement))
    }))
}

/// Whether `inner` is `outer` or sits inside it.
pub fn is_within(inner: &Element, outer: &Element) -> bool {
    let outer: &CFType = &outer.0;
    let mut cur = inner.clone();
    for _ in 0..64 {
        if <CFType as PartialEq>::eq(&cur.0, outer) {
            return true;
        }
        match cur.element("AXParent") {
            Some(parent) => cur = parent,
            None => return false,
        }
    }
    false
}

/// Whether the element sits in a web page (an AXWebArea above it), as
/// opposed to the browser's own toolbar, tabs and address bar.
pub fn in_web_area(el: &Element) -> bool {
    let mut cur = el.clone();
    for _ in 0..64 {
        if cur.string("AXRole").as_deref() == Some("AXWebArea") {
            return true;
        }
        match cur.element("AXParent") {
            Some(parent) => cur = parent,
            None => return false,
        }
    }
    false
}

/// Element ids handed out by the last tree read.
#[derive(Default)]
pub struct ElementTable {
    elements: Vec<Element>,
}

impl ElementTable {
    pub fn get(&self, id: &str) -> Result<&Element> {
        let n: usize = id
            .trim_start_matches('e')
            .parse()
            .map_err(|_| anyhow!("\"{id}\" is not an element id (they look like e12)"))?;
        self.elements
            .get(n)
            .ok_or_else(|| anyhow!("no element {id}; read the tree again (ids reset each read)"))
    }
}

/// Roles that only group others; unnamed ones are flattened away.
pub(crate) const GROUPING: &[&str] = &["AXGroup", "AXUnknown", "AXSplitGroup", "AXLayoutArea"];

/// Everything the tree shows of an element, asked for in one message.
const ATTRIBUTES: [&str; 13] = [
    "AXRole",
    "AXSubrole",
    "AXTitle",
    "AXDescription",
    "AXLabel",
    "AXValue",
    "AXPlaceholderValue",
    "AXPosition",
    "AXSize",
    "AXEnabled",
    "AXFocused",
    "AXSelected",
    "AXChildren",
];

/// A list with more children than this has the off-screen ones read without
/// their contents.
const LONG_LIST: usize = 40;

/// One element's attributes; `C` is a child's handle.
pub(crate) struct Attrs<C> {
    role: Option<String>,
    subrole: Option<String>,
    title: Option<String>,
    description: Option<String>,
    label: Option<String>,
    value: Option<String>,
    placeholder: Option<String>,
    position: Option<CGPoint>,
    size: Option<CGSize>,
    enabled: Option<bool>,
    focused: bool,
    selected: bool,
    children: Vec<C>,
}

/// What the walk reads elements through: each call is a round trip to the app.
pub(crate) trait Source: Clone {
    fn read(&self) -> Attrs<Self>;
    fn action_names(&self) -> Vec<String>;
}

/// The values of [`ATTRIBUTES`], in order. A missing one is a placeholder
/// (an error `AXValue` or a null) that none of the casts accept.
fn decode(values: Vec<Option<CFRetained<CFType>>>) -> Attrs<Element> {
    let mut values = values.into_iter();
    let mut next = || values.next().flatten();
    let text = |v: Option<CFRetained<CFType>>| v.and_then(|v| describe_value(&v));
    let flag = |v: Option<CFRetained<CFType>>| {
        v.and_then(|v| v.downcast_ref::<CFBoolean>().map(|b| b.as_bool()))
    };
    Attrs {
        role: text(next()),
        subrole: text(next()),
        title: text(next()),
        description: text(next()),
        label: text(next()),
        value: text(next()),
        placeholder: text(next()),
        position: next().and_then(|v| ax_value(&v, AXValueType::CGPoint)),
        size: next().and_then(|v| ax_value(&v, AXValueType::CGSize)),
        enabled: flag(next()),
        focused: flag(next()) == Some(true),
        selected: flag(next()) == Some(true),
        children: next().map(elements_in).unwrap_or_default(),
    }
}

impl Source for Element {
    fn read(&self) -> Attrs<Self> {
        // The app element's timeout does not pass to its children.
        unsafe { self.0.set_messaging_timeout(2.0) };
        let names: Vec<CFRetained<CFString>> = ATTRIBUTES.iter().map(|n| cfstr(n)).collect();
        let names = CFArray::from_retained_objects(&names);
        let mut out: *const CFArray = std::ptr::null();
        let err = unsafe {
            self.0.copy_multiple_attribute_values(
                names.as_opaque(),
                AXCopyMultipleAttributeOptions(0),
                NonNull::from(&mut out),
            )
        };
        if err == AXError::Success && !out.is_null() {
            let out = unsafe { CFRetained::from_raw(NonNull::new_unchecked(out as *mut CFArray)) };
            let out: &CFArray<CFType> = unsafe { out.cast_unchecked() };
            return decode(out.iter().map(Some).collect());
        }
        // A hung app is not asked thirteen more times; one that does not
        // take the batch is asked one attribute at a time.
        if err == AXError::CannotComplete {
            return decode(Vec::new());
        }
        decode(ATTRIBUTES.iter().map(|n| self.attr(n)).collect())
    }

    fn action_names(&self) -> Vec<String> {
        self.actions()
    }
}

pub fn read_tree(
    root: &Element,
    origin: CGPoint,
    opts: &TreeOptions,
    table: &mut ElementTable,
) -> UiNode {
    tree(root, origin, opts, &mut table.elements)
}

fn tree<S: Source>(root: &S, origin: CGPoint, opts: &TreeOptions, table: &mut Vec<S>) -> UiNode {
    table.clear();
    let mut walker = Walker {
        origin,
        opts,
        budget: opts.max_nodes,
        table,
    };
    let mut nodes = walker.walk(root, 0, Around::default());
    match nodes.len() {
        1 => nodes.pop().unwrap(),
        _ => UiNode {
            id: "root".into(),
            role: "AXWindow".into(),
            children: nodes,
            enabled: true,
            ..Default::default()
        },
    }
}

/// What an element's ancestors say about it.
#[derive(Clone, Copy, Default)]
struct Around {
    /// The part of the screen it can show in.
    clip: Option<CGRect>,
    web: bool,
    /// A child of a long list.
    in_long_list: bool,
}

fn overlap(a: CGRect, b: CGRect) -> CGRect {
    let x = a.origin.x.max(b.origin.x);
    let y = a.origin.y.max(b.origin.y);
    let right = (a.origin.x + a.size.width).min(b.origin.x + b.size.width);
    let bottom = (a.origin.y + a.size.height).min(b.origin.y + b.size.height);
    CGRect {
        origin: CGPoint { x, y },
        size: CGSize {
            width: (right - x).max(0.0),
            height: (bottom - y).max(0.0),
        },
    }
}

struct Walker<'a, S> {
    origin: CGPoint,
    opts: &'a TreeOptions,
    budget: usize,
    table: &'a mut Vec<S>,
}

impl<S: Source> Walker<'_, S> {
    fn walk(&mut self, el: &S, depth: usize, around: Around) -> Vec<UiNode> {
        if self.budget == 0 {
            return Vec::new();
        }
        self.budget -= 1;
        let a = el.read();
        let mut role = a.role.unwrap_or_else(|| "AXUnknown".into());
        // A password field is a text field by role; only its subrole tells,
        // and its value is never printed.
        let secure = a.subrole.as_deref() == Some("AXSecureTextField");
        if secure {
            role = "AXSecureTextField".into();
        }
        let filled = |s: Option<String>| s.filter(|s| !s.is_empty());
        let name = filled(a.title);
        let description = filled(a.description);
        // Static text carries its words in AXValue; show them as the name.
        let (name, value) = match (name, a.value.filter(|_| !secure)) {
            (None, v) if role == "AXStaticText" => (v, None),
            (n, v) => (n, filled(v)),
        };
        // Window buttons and the like have only a subrole to go by.
        // A field's placeholder ("Departing from") is often all that names it.
        let name = name
            .or_else(|| filled(a.label))
            .or_else(|| filled(a.placeholder))
            .or_else(|| {
                (description.is_none())
                    .then_some(a.subrole)
                    .flatten()
                    .filter(|s| s.ends_with("Button"))
                    .map(|s| s.trim_start_matches("AX").to_string())
            });
        let frame = a
            .position
            .zip(a.size)
            .map(|(origin, size)| CGRect { origin, size });

        // A row nobody can see keeps its line, so the list's length stands,
        // and is not looked into. Web pages are read whole.
        let offscreen = around.in_long_list
            && !a.focused
            && !a.selected
            && frame.zip(around.clip).is_some_and(|(f, c)| {
                let seen = overlap(f, c).size;
                f.size.width > 0.0
                    && f.size.height > 0.0
                    && (seen.width == 0.0 || seen.height == 0.0)
            });
        let web = around.web || role == "AXWebArea";
        let children_els = if depth < self.opts.max_depth && !offscreen {
            a.children
        } else {
            Vec::new()
        };
        let inside = Around {
            clip: match (role.as_str(), frame) {
                // Menus and popovers may hang outside their window.
                ("AXWindow" | "AXSheet" | "AXMenu" | "AXPopover", Some(f)) => Some(f),
                ("AXScrollArea", Some(f)) => Some(around.clip.map_or(f, |c| overlap(c, f))),
                _ => around.clip,
            },
            web,
            in_long_list: !web
                && matches!(role.as_str(), "AXTable" | "AXOutline" | "AXList")
                && children_els.len() > LONG_LIST,
        };

        let flatten = !offscreen
            && GROUPING.contains(&role.as_str())
            && name.is_none()
            && description.is_none()
            && value.is_none();
        // Ids in reading order: a parent before its children.
        let id = (!flatten).then(|| {
            self.table.push(el.clone());
            format!("e{}", self.table.len() - 1)
        });
        let mut children = Vec::new();
        for c in &children_els {
            children.extend(self.walk(c, depth + 1, inside));
        }
        let Some(id) = id else {
            return children;
        };
        let origin = self.origin;
        let frame = frame.map(|f| Rect {
            x: f.origin.x - origin.x,
            y: f.origin.y - origin.y,
            width: f.size.width,
            height: f.size.height,
        });
        let actions = el
            .action_names()
            .into_iter()
            .filter(|a| {
                a != "AXScrollToVisible" && a != "AXShowDefaultUI" && a != "AXShowAlternateUI"
            })
            .map(|a| a.trim_start_matches("AX").to_lowercase())
            .collect();
        vec![UiNode {
            id,
            role: role.trim_start_matches("AX").to_string(),
            name,
            value,
            description,
            frame,
            actions,
            enabled: a.enabled.unwrap_or(true),
            focused: a.focused,
            children,
        }]
    }
}

/// What a click on an element by its id needs of it.
pub(crate) trait Pressable {
    fn press(&self) -> AXError;
    /// Its centre, when a click there would land on it.
    fn reachable(&self) -> Option<CGPoint>;
    /// Gives it keyboard focus or selects it. False when it takes neither.
    fn focus_or_select(&self) -> bool;
    fn offered(&self) -> Vec<String>;
    fn role(&self) -> String;
}

/// An element of the app `pid`, for [`press`].
pub(crate) struct Aimed<'a> {
    pub el: &'a Element,
    pub pid: i32,
}

impl Pressable for Aimed<'_> {
    fn press(&self) -> AXError {
        unsafe { self.el.0.perform_action(&cfstr("AXPress")) }
    }

    fn reachable(&self) -> Option<CGPoint> {
        let f = self.el.frame()?;
        let at = CGPoint {
            x: f.origin.x + f.size.width / 2.0,
            y: f.origin.y + f.size.height / 2.0,
        };
        let visible = f.size.width >= 1.0 && f.size.height >= 1.0;
        (visible && element_at(self.pid, at).is_some_and(|hit| is_within(&hit, self.el)))
            .then_some(at)
    }

    fn focus_or_select(&self) -> bool {
        ["AXFocused", "AXSelected"]
            .iter()
            .any(|name| self.el.settable(name) && self.el.set(name, CFBoolean::new(true)).is_ok())
    }

    fn offered(&self) -> Vec<String> {
        self.el.actions()
    }

    fn role(&self) -> String {
        self.el
            .string("AXRole")
            .unwrap_or_else(|| "AXUnknown".into())
    }
}

/// Presses an element. Rows, cells and many fields offer no AXPress
/// (AXError -25206): those get what a click would do to them, a real click
/// at their centre when that lands on them, else focus or selection.
pub(crate) fn press(el: &impl Pressable, click: impl FnOnce(CGPoint) -> Result<()>) -> Result<()> {
    let err = el.press();
    if err != AXError::ActionUnsupported {
        return check(err, "AXPress");
    }
    if let Some(at) = el.reachable() {
        return click(at);
    }
    if el.focus_or_select() {
        return Ok(());
    }
    let offered = el.offered();
    let offered = if offered.is_empty() {
        "none".to_string()
    } else {
        offered.join(", ")
    };
    bail!(
        "cannot click this {}: it has no press action (its actions: {offered}), it is off screen or covered, and it takes neither focus nor selection. Scroll it into view, or act on another element",
        el.role().trim_start_matches("AX")
    )
}

/// Selects all the text of the app's focused text element. An AppKit app in
/// the background ignores cmd+a as keys. False when there is no such element,
/// or it did not take the selection.
pub fn select_all_text(pid: i32) -> bool {
    let Some(el) = Element::application(pid).element("AXFocusedUIElement") else {
        return false;
    };
    let text = matches!(
        el.string("AXRole").as_deref(),
        Some("AXTextArea" | "AXTextField" | "AXComboBox")
    );
    let Some(length) = el.number("AXNumberOfCharacters").filter(|_| text) else {
        return false;
    };
    let all = [0, length as isize];
    // SAFETY: a CFRange is two isize: location, length.
    let Some(range) = (unsafe { AXValue::new(AXValueType::CFRange, NonNull::from(&all).cast()) })
    else {
        return false;
    };
    let selected =
        || ax_value::<[isize; 2]>(&*el.attr("AXSelectedTextRange")?, AXValueType::CFRange);
    el.set("AXSelectedTextRange", &range).is_ok() && selected() == Some(all)
}

/// "press", "showmenu", "AXPress" → "AXPress", "AXShowMenu".
pub fn action_name(name: &str) -> String {
    if name.starts_with("AX") {
        return name.to_string();
    }
    let known = [
        "AXPress",
        "AXShowMenu",
        "AXConfirm",
        "AXCancel",
        "AXIncrement",
        "AXDecrement",
        "AXRaise",
        "AXPick",
        "AXOpen",
        "AXScrollToVisible",
    ];
    let want = format!("ax{}", name.to_lowercase().replace(['_', ' ', '-'], ""));
    known
        .iter()
        .find(|k| k.to_lowercase() == want)
        .map(|k| k.to_string())
        .unwrap_or_else(|| format!("AX{}{}", name[..1].to_uppercase(), &name[1..]))
}

pub fn cf_string(s: &str) -> CFRetained<CFString> {
    cfstr(s)
}

#[cfg(test)]
mod tests;
