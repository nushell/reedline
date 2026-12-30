use std::collections::VecDeque;

/// The most bytes the states to undo and redo may take.
///
/// Each state is a whole copy of the text, so a counted edit that makes it
/// grow (`65535p`) would take more memory than there is.
const MAX_HELD: usize = 64 << 20;

/// How many bytes a state takes, about.
pub(super) trait Footprint {
    fn footprint(&self) -> usize;
}

#[derive(Debug, PartialEq, Eq)]
pub(super) struct EditStack<T> {
    /// States before the current one, oldest first.
    undo: VecDeque<T>,
    /// The state currently pointed at. Always exists, so no index bounds to check.
    current: T,
    /// States after the current one, nearest first (a stack).
    redo: Vec<T>,
    /// Footprint of `undo` and `redo` together.
    held: usize,
}

impl<T> EditStack<T> {
    pub(super) fn new() -> Self
    where
        T: Default,
    {
        EditStack {
            undo: VecDeque::new(),
            current: T::default(),
            redo: Vec::new(),
            held: 0,
        }
    }
}

impl<T> EditStack<T>
where
    T: Default + Footprint,
{
    /// Go back one point in the undo stack. If present on first edit do nothing
    pub(super) fn undo(&mut self) -> &T {
        if let Some(prev) = self.undo.pop_back() {
            self.held -= prev.footprint();
            let cur = std::mem::replace(&mut self.current, prev);
            self.held += cur.footprint();
            self.redo.push(cur);
        }
        &self.current
    }

    /// Go forward one point in the undo stack. If present on the last edit do nothing
    pub(super) fn redo(&mut self) -> &T {
        if let Some(next) = self.redo.pop() {
            self.held -= next.footprint();
            let cur = std::mem::replace(&mut self.current, next);
            self.held += cur.footprint();
            self.undo.push_back(cur);
        }
        &self.current
    }

    /// Insert a new entry to the undo stack.
    /// NOTE: (IMP): If we have hit undo a few times then discard all the other values that come
    /// after the current point
    pub(super) fn insert(&mut self, value: T) {
        self.held -= self.redo.drain(..).map(|s| s.footprint()).sum::<usize>();
        let prev = std::mem::replace(&mut self.current, value);
        self.held += prev.footprint();
        self.undo.push_back(prev);
        while self.held > MAX_HELD {
            let Some(oldest) = self.undo.pop_front() else {
                break;
            };
            self.held -= oldest.footprint();
        }
    }

    /// Reset the stack to the initial state
    pub(super) fn reset(&mut self) {
        self.undo.clear();
        self.redo.clear();
        self.held = 0;
        self.current = T::default();
    }

    /// Return the entry currently being pointed to
    pub(super) fn current(&mut self) -> &T {
        &self.current
    }
}

#[cfg(test)]
mod test {
    use super::*;
    use pretty_assertions::assert_eq;
    use rstest::rstest;

    impl Footprint for isize {
        fn footprint(&self) -> usize {
            1
        }
    }

    /// A state that says itself how much it takes.
    #[derive(Default)]
    struct Sized(usize);

    impl Footprint for Sized {
        fn footprint(&self) -> usize {
            self.0
        }
    }

    #[test]
    fn the_oldest_states_go_once_too_much_is_held() {
        let mut stack = EditStack::new();
        for _ in 0..10 {
            stack.insert(Sized(MAX_HELD / 4));
        }

        assert_eq!(stack.undo.len(), 4);
        assert_eq!(stack.held, MAX_HELD);
        (0..10).for_each(|_| _ = stack.undo());
        assert_eq!((stack.undo.len(), stack.redo.len()), (0, 4));
        (0..10).for_each(|_| _ = stack.redo());
        assert_eq!(stack.held, MAX_HELD);
    }

    fn edit_stack<T>(values: &[T], index: usize) -> EditStack<T>
    where
        T: Clone,
    {
        let (before, rest) = values.split_at(index);
        let (current, after) = rest.split_first().expect("index within values");
        EditStack {
            undo: before.iter().cloned().collect(),
            current: current.clone(),
            redo: after.iter().rev().cloned().collect(),
            held: values.len() - 1,
        }
    }

    #[rstest]
    #[case(edit_stack(&[1, 2, 3][..], 2), 2)]
    #[case(edit_stack(&[1][..], 0), 1)]
    fn undo_works(#[case] stack: EditStack<isize>, #[case] value_after_undo: isize) {
        let mut stack = stack;

        let value = stack.undo();
        assert_eq!(*value, value_after_undo);
    }

    #[rstest]
    #[case(edit_stack(&[1, 2, 3][..], 1), 3)]
    #[case(edit_stack(&[1][..], 0), 1)]
    fn redo_works(#[case] stack: EditStack<isize>, #[case] value_after_undo: isize) {
        let mut stack = stack;

        let value = stack.redo();
        assert_eq!(*value, value_after_undo);
    }

    #[rstest]
    #[case(edit_stack(&[1, 2, 3][..], 1), 4, edit_stack(&[1, 2, 4], 2))]
    #[case(edit_stack(&[1, 2, 3][..], 2), 3, edit_stack(&[1, 2, 3, 3], 3))]
    fn insert_works(
        #[case] old_stack: EditStack<isize>,
        #[case] value_to_insert: isize,
        #[case] expected_stack: EditStack<isize>,
    ) {
        let mut stack = old_stack;

        stack.insert(value_to_insert);
        assert_eq!(stack, expected_stack);
    }
}
