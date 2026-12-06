//! Keyboard focus helpers: Tab / Shift+Tab traversal limited to one layer of
//! one window, and the ids of the inputs that take focus when they appear.
//!
//! Iced runs a widget operation over every open window in turn, so the built-in
//! `focus_next` would walk into other windows and into the page hidden under a
//! dialog. The operation here only looks at widgets inside the container that
//! carries the scope id.

use iced::advanced::widget::operation::{Focusable, Outcome};
use iced::advanced::widget::{Id, Operation};
use iced::window;
use iced::Rectangle;

/// Search box of the command palette.
pub const PALETTE_INPUT: &str = "palette-search-input";
/// Passcode box of the lock screen.
pub const LOCK_INPUT: &str = "lock-passcode-input";
/// Text box of the SFTP inline prompt (new folder, rename, permissions).
pub const SFTP_PROMPT_INPUT: &str = "sftp-prompt-input";
/// Find box of the terminal.
pub const TERMINAL_SEARCH_INPUT: &str = "terminal-search-input";
/// Password box of the secrets import / export form.
pub const SECRETS_BUNDLE_INPUT: &str = "secrets-bundle-input";

/// Which layer of a window Tab moves through.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Layer {
    /// The page itself.
    Base,
    /// A dialog or panel drawn over the page.
    Overlay,
    /// The command palette, drawn over everything.
    Palette,
}

/// Id of the container that wraps one layer of one window.
pub fn scope_id(window: window::Id, layer: Layer) -> String {
    let layer = match layer {
        Layer::Base => "base",
        Layer::Overlay => "overlay",
        Layer::Palette => "palette",
    };
    format!("focus-scope-{window:?}-{layer}")
}

/// Index of the widget that gets focus after a Tab (`forward`) or Shift+Tab.
/// With nothing focused, Tab starts at the first widget and Shift+Tab at the last.
pub fn next_index(focused: Option<usize>, total: usize, forward: bool) -> Option<usize> {
    if total == 0 {
        return None;
    }
    Some(match (focused, forward) {
        (None, true) => 0,
        (None, false) => total - 1,
        (Some(i), true) => (i + 1) % total,
        (Some(i), false) => (i + total - 1) % total,
    })
}

/// Tracks whether the widget being visited lies inside the scope container.
struct Scope {
    target: Id,
    /// Set by `container` for the container whose children come next.
    entering: bool,
    depth: usize,
}

impl Scope {
    fn new(target: Id) -> Self {
        Self {
            target,
            entering: false,
            depth: 0,
        }
    }

    fn container(&mut self, id: Option<&Id>) {
        self.entering = id == Some(&self.target);
    }

    fn inside(&self) -> bool {
        self.depth > 0
    }
}

/// First pass: counts the focusable widgets of the scope.
struct CountInScope {
    scope: Scope,
    forward: bool,
    focused: Option<usize>,
    total: usize,
}

impl<T: Send + 'static> Operation<T> for CountInScope {
    fn traverse(&mut self, operate: &mut dyn FnMut(&mut dyn Operation<T>)) {
        let entered = std::mem::take(&mut self.scope.entering);
        if entered {
            self.scope.depth += 1;
        }
        operate(self);
        if entered {
            self.scope.depth -= 1;
        }
    }

    fn container(&mut self, id: Option<&Id>, _bounds: Rectangle) {
        self.scope.container(id);
    }

    fn focusable(&mut self, _id: Option<&Id>, _bounds: Rectangle, state: &mut dyn Focusable) {
        if !self.scope.inside() {
            return;
        }
        if state.is_focused() && self.focused.is_none() {
            self.focused = Some(self.total);
        }
        self.total += 1;
    }

    fn finish(&self) -> Outcome<T> {
        match next_index(self.focused, self.total, self.forward) {
            Some(target) => Outcome::Chain(Box::new(FocusInScope {
                scope: Scope::new(self.scope.target.clone()),
                target,
                current: 0,
            })),
            None => Outcome::None,
        }
    }
}

/// Second pass: focuses the chosen widget and takes focus from the others.
struct FocusInScope {
    scope: Scope,
    target: usize,
    current: usize,
}

impl<T: Send + 'static> Operation<T> for FocusInScope {
    fn traverse(&mut self, operate: &mut dyn FnMut(&mut dyn Operation<T>)) {
        let entered = std::mem::take(&mut self.scope.entering);
        if entered {
            self.scope.depth += 1;
        }
        operate(self);
        if entered {
            self.scope.depth -= 1;
        }
    }

    fn container(&mut self, id: Option<&Id>, _bounds: Rectangle) {
        self.scope.container(id);
    }

    fn focusable(&mut self, _id: Option<&Id>, _bounds: Rectangle, state: &mut dyn Focusable) {
        if !self.scope.inside() {
            return;
        }
        if self.current == self.target {
            state.focus();
        } else {
            state.unfocus();
        }
        self.current += 1;
    }
}

/// Moves focus to the next (or previous) focusable widget inside the container
/// with the given id. Widgets outside it are not touched.
pub fn focus_step<T: Send + 'static>(scope: String, forward: bool) -> impl Operation<T> {
    CountInScope {
        scope: Scope::new(Id::from(scope)),
        forward,
        focused: None,
        total: 0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Default)]
    struct Fake {
        focused: bool,
    }

    impl Focusable for Fake {
        fn is_focused(&self) -> bool {
            self.focused
        }
        fn focus(&mut self) {
            self.focused = true;
        }
        fn unfocus(&mut self) {
            self.focused = false;
        }
    }

    /// A window with two inputs outside the scope and three inside it.
    struct Tree {
        outside: Vec<Fake>,
        inside: Vec<Fake>,
    }

    impl Tree {
        fn new() -> Self {
            Self {
                outside: (0..2).map(|_| Fake::default()).collect(),
                inside: (0..3).map(|_| Fake::default()).collect(),
            }
        }

        fn walk(&mut self, op: &mut dyn Operation<()>) {
            let bounds = Rectangle::default();
            let scope = Id::from("scope");
            op.container(None, bounds);
            op.traverse(&mut |op| {
                for f in &mut self.outside {
                    op.focusable(None, bounds, f);
                }
                op.container(Some(&scope), bounds);
                op.traverse(&mut |op| {
                    // A nested unnamed container must stay inside the scope.
                    op.container(None, bounds);
                    op.traverse(&mut |op| {
                        for f in &mut self.inside {
                            op.focusable(None, bounds, f);
                        }
                    });
                });
            });
        }

        fn step(&mut self, forward: bool) {
            let mut op: Box<dyn Operation<()>> =
                Box::new(focus_step::<()>("scope".to_string(), forward));
            loop {
                self.walk(op.as_mut());
                match op.finish() {
                    Outcome::Chain(next) => op = next,
                    _ => break,
                }
            }
        }

        fn focused_inside(&self) -> Vec<bool> {
            self.inside.iter().map(|f| f.focused).collect()
        }
    }

    #[test]
    fn next_index_wraps_both_ways() {
        assert_eq!(next_index(None, 0, true), None);
        assert_eq!(next_index(None, 3, true), Some(0));
        assert_eq!(next_index(None, 3, false), Some(2));
        assert_eq!(next_index(Some(2), 3, true), Some(0));
        assert_eq!(next_index(Some(0), 3, false), Some(2));
        assert_eq!(next_index(Some(1), 3, true), Some(2));
    }

    #[test]
    fn tab_walks_only_the_scope() {
        let mut tree = Tree::new();
        tree.outside[0].focused = true;
        tree.step(true);
        assert_eq!(tree.focused_inside(), [true, false, false]);
        tree.step(true);
        assert_eq!(tree.focused_inside(), [false, true, false]);
        tree.step(true);
        tree.step(true);
        assert_eq!(tree.focused_inside(), [true, false, false]);
        // The input outside the scope keeps whatever state it had.
        assert!(tree.outside[0].focused);
    }

    #[test]
    fn shift_tab_goes_backwards() {
        let mut tree = Tree::new();
        tree.step(false);
        assert_eq!(tree.focused_inside(), [false, false, true]);
        tree.step(false);
        assert_eq!(tree.focused_inside(), [false, true, false]);
    }

    #[test]
    fn scope_ids_differ_per_layer() {
        let w = window::Id::unique();
        assert_ne!(scope_id(w, Layer::Base), scope_id(w, Layer::Overlay));
        assert_ne!(scope_id(w, Layer::Overlay), scope_id(w, Layer::Palette));
        assert_ne!(
            scope_id(w, Layer::Base),
            scope_id(window::Id::unique(), Layer::Base)
        );
    }
}
