#[cfg(feature = "debug-hooks")]
use std::fmt::{self, Write};
#[cfg(feature = "debug-hooks")]
use std::sync::atomic::{AtomicU64, Ordering};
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
struct ConsoleSubscriber;

#[cfg(feature = "debug-hooks")]
static NEXT_SPAN_ID: AtomicU64 = AtomicU64::new(1);

#[cfg(feature = "debug-hooks")]
impl Subscriber for ConsoleSubscriber {
    fn enabled(&self, _metadata: &Metadata<'_>) -> bool {
        true
    }

    fn new_span(&self, _span: &span::Attributes<'_>) -> span::Id {
        span::Id::from_u64(NEXT_SPAN_ID.fetch_add(1, Ordering::Relaxed))
    }

    fn record(&self, _span: &span::Id, _values: &span::Record<'_>) {}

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

    fn enter(&self, _span: &span::Id) {}

    fn exit(&self, _span: &span::Id) {}
}

#[cfg(feature = "debug-hooks")]
pub(crate) fn set_debug_subscriber() {
    let _ = tracing::subscriber::set_global_default(ConsoleSubscriber);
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
