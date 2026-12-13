use super::{DeleteSpan, EventHint, StyleMeta};

// Keep the last entry in its mergeable form. A subscriber may attach even
// during pre-commit, so retain all earlier event positions and lengths.
#[derive(Debug)]
enum PlainHint {
    Insert {
        pos: u32,
        event_len: u32,
        unicode_len: u32,
    },
    Delete {
        span: DeleteSpan,
        unicode_len: usize,
    },
}

impl PlainHint {
    fn pack(e: &EventHint) -> Option<Self> {
        match e {
            EventHint::InsertText {
                pos,
                event_len,
                unicode_len,
                styles,
            } if styles.is_empty() => Some(Self::Insert {
                pos: *pos,
                event_len: *event_len,
                unicode_len: *unicode_len,
            }),
            EventHint::DeleteText { span, unicode_len } => Some(Self::Delete {
                span: *span,
                unicode_len: *unicode_len,
            }),
            _ => None,
        }
    }
    fn unpack(self) -> EventHint {
        match self {
            Self::Insert {
                pos,
                event_len,
                unicode_len,
            } => EventHint::InsertText {
                pos,
                event_len,
                unicode_len,
                styles: StyleMeta::default(),
            },
            Self::Delete { span, unicode_len } => EventHint::DeleteText { span, unicode_len },
        }
    }
}

#[derive(Debug)]
enum HintPrefix {
    Plain(Vec<PlainHint>),
    Full(Vec<EventHint>),
}

#[derive(Debug)]
pub(super) struct PendingHints {
    prefix: HintPrefix,
    tail: Option<EventHint>,
}

impl Default for PendingHints {
    fn default() -> Self {
        Self {
            prefix: HintPrefix::Plain(Vec::new()),
            tail: None,
        }
    }
}

impl PendingHints {
    pub(super) fn push(&mut self, event: EventHint) {
        if let Some(old) = self.tail.replace(event) {
            match &mut self.prefix {
                HintPrefix::Plain(v) => {
                    if let Some(p) = PlainHint::pack(&old) {
                        v.push(p)
                    } else {
                        let mut full = Vec::with_capacity(v.len() + 1);
                        full.extend(v.drain(..).map(PlainHint::unpack));
                        full.push(old);
                        self.prefix = HintPrefix::Full(full)
                    }
                }
                HintPrefix::Full(v) => v.push(old),
            }
        }
    }
    pub(super) fn len(&self) -> usize {
        usize::from(self.tail.is_some())
            + match &self.prefix {
                HintPrefix::Plain(v) => v.len(),
                HintPrefix::Full(v) => v.len(),
            }
    }
    pub(super) fn last(&self) -> Option<&EventHint> {
        self.tail.as_ref()
    }
    pub(super) fn last_mut(&mut self) -> Option<&mut EventHint> {
        self.tail.as_mut()
    }
    pub(super) fn restore(&mut self, len: usize, tail: EventHint) {
        debug_assert!(len > 0 && len <= self.len());
        match &mut self.prefix {
            HintPrefix::Plain(v) => v.truncate(len - 1),
            HintPrefix::Full(v) => v.truncate(len - 1),
        }
        self.tail = Some(tail)
    }
    pub(super) fn heap_bytes(&self) -> usize {
        match &self.prefix {
            HintPrefix::Plain(v) => v.capacity() * std::mem::size_of::<PlainHint>(),
            HintPrefix::Full(v) => v.capacity() * std::mem::size_of::<EventHint>(),
        }
    }
    pub(super) fn into_iter(self) -> impl Iterator<Item = EventHint> {
        let prefix = match self.prefix {
            HintPrefix::Plain(v) => either::Either::Left(v.into_iter().map(PlainHint::unpack)),
            HintPrefix::Full(v) => either::Either::Right(v.into_iter()),
        };
        prefix.chain(self.tail)
    }
}
