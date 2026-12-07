#[cfg(feature = "debug-hooks")]
use std::fmt::{self, Write};
#[cfg(feature = "debug-hooks")]
use std::sync::atomic::{AtomicU64, Ordering};
#[cfg(feature = "debug-hooks")]
use loro_internal::FxHashMap;
#[cfg(feature = "debug-hooks")]
use parking_lot::Mutex;
#[cfg(feature = "debug-hooks")]
use tracing::field::{Field, Visit};
#[cfg(feature = "debug-hooks")]
use tracing::{span, Event, Level, Metadata, Subscriber};
use wasm_bindgen::prelude::wasm_bindgen;

#[wasm_bindgen]
extern "C" {
    // Use `js_namespace` here to bind `console.log(..)` instead of just
    // `log(..)`
    #[wasm_bindgen(js_namespace = console)]
    pub fn log(s: &str);
    #[wasm_bindgen(js_namespace = console)]
    pub fn warn(s: &str);
    #[wasm_bindgen(js_namespace = console)]
    pub fn error(s: &str);

    #[cfg(feature = "debug-hooks")]
    #[wasm_bindgen(catch, js_namespace = performance)]
    fn mark(name: &str) -> Result<(), wasm_bindgen::JsValue>;
    #[cfg(feature = "debug-hooks")]
    #[wasm_bindgen(catch, js_namespace = performance)]
    fn measure(name: &str, start_mark: &str) -> Result<(), wasm_bindgen::JsValue>;
    #[cfg(feature = "debug-hooks")]
    #[wasm_bindgen(catch, js_namespace = performance, js_name = clearMarks)]
    fn clear_marks(name: &str) -> Result<(), wasm_bindgen::JsValue>;
}

#[cfg(feature = "debug-hooks")]
struct EventFormatter {
    out: String,
}

#[cfg(feature = "debug-hooks")]
impl Visit for EventFormatter {
    fn record_debug(&mut self, field: &Field, value: &dyn fmt::Debug) {
        if field.name() == "message" {
            let _ = write!(self.out, " {value:?}");
        } else {
            let _ = write!(self.out, " {}={value:?}", field.name());
        }
    }
}

#[cfg(feature = "debug-hooks")]
struct ConsoleSubscriber {
    spans: Mutex<FxHashMap<u64, String>>,
}

#[cfg(feature = "debug-hooks")]
static NEXT_SPAN_ID: AtomicU64 = AtomicU64::new(1);

#[cfg(feature = "debug-hooks")]
impl ConsoleSubscriber {
    fn new() -> Self {
        Self {
            spans: Mutex::new(FxHashMap::default()),
        }
    }

    fn mark_name(id: &span::Id) -> String {
        format!("t{:x}", id.into_u64())
    }
}

#[cfg(feature = "debug-hooks")]
impl Subscriber for ConsoleSubscriber {
    fn enabled(&self, _metadata: &Metadata<'_>) -> bool {
        true
    }

    fn new_span(&self, span: &span::Attributes<'_>) -> span::Id {
        let raw_id = NEXT_SPAN_ID.fetch_add(1, Ordering::Relaxed);
        let meta = span.metadata();
        let mut label = format!("\"{}\" {}", meta.name(), meta.module_path().unwrap_or("..."));
        let mut fmt = EventFormatter { out: String::new() };
        span.record(&mut fmt);
        if !fmt.out.is_empty() {
            label.push_str(&fmt.out);
        }
        self.spans.lock().insert(raw_id, label);
        span::Id::from_u64(raw_id)
    }

    fn record(&self, span: &span::Id, values: &span::Record<'_>) {
        let mut fmt = EventFormatter { out: String::new() };
        values.record(&mut fmt);
        if !fmt.out.is_empty() {
            if let Some(label) = self.spans.lock().get_mut(&span.into_u64()) {
                label.push_str(&fmt.out);
            }
        }
    }

    fn record_follows_from(&self, _span: &span::Id, _follows: &span::Id) {}

    fn event(&self, event: &Event<'_>) {
        let meta = event.metadata();
        let mut fmt = EventFormatter {
            out: format!("[{} {}]", meta.level(), meta.target()),
        };
        event.record(&mut fmt);
        match *meta.level() {
            Level::ERROR => error(&fmt.out),
            Level::WARN => warn(&fmt.out),
            _ => log(&fmt.out),
        }
    }

    fn enter(&self, span: &span::Id) {
        let _ = mark(&Self::mark_name(span));
    }

    fn exit(&self, span: &span::Id) {
        let mark_name = Self::mark_name(span);
        let label = self.spans.lock().get(&span.into_u64()).cloned();
        if let Some(label) = label {
            let _ = measure(&label, &mark_name);
        }
        let _ = clear_marks(&mark_name);
    }

    fn try_close(&self, id: span::Id) -> bool {
        self.spans.lock().remove(&id.into_u64());
        true
    }
}

#[cfg(feature = "debug-hooks")]
pub(crate) fn set_debug_subscriber() {
    let _ = tracing::subscriber::set_global_default(ConsoleSubscriber::new());
}

/// Console log macro.
#[macro_export]
macro_rules! console_log {
    // Note that this is using the `log` function imported above during
    // `bare_bones`
    ($($t:tt)*) => ($crate::log::log(&format_args!($($t)*).to_string()))
}

/// Console log macro.
#[macro_export]
macro_rules! console_error {
    // Note that this is using the `log` function imported above during
    // `bare_bones`
    ($($t:tt)*) => ($crate::log::error(&format_args!($($t)*).to_string()))
}

/// Console log macro.
#[macro_export]
macro_rules! console_warn {
    // Note that this is using the `log` function imported above during
    // `bare_bones`
    ($($t:tt)*) => ($crate::log::warn(&format_args!($($t)*).to_string()))
}
