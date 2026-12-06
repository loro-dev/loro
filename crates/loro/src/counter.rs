use loro_internal::{handler::counter::CounterHandler, HandlerTrait, LoroResult};

/// A counter that can be incremented or decremented.
#[derive(Debug, Clone)]
pub struct LoroCounter {
    pub(crate) handler: CounterHandler,
}

impl_container_trait!(LoroCounter, CounterHandler, Counter, detached);

impl LoroCounter {
    delegate_methods! {
        self.handler;
        /// Increment the counter by the given value.
        pub fn increment(&self, value: f64) -> LoroResult<()>;
        /// Decrement the counter by the given value.
        pub fn decrement(&self, value: f64) -> LoroResult<()>;
        /// Get the current value of the counter.
        pub fn get_value(&self) -> f64 => self.handler.get_value().into_double().unwrap();
        /// Get the current value of the counter
        pub fn get(&self) -> f64 => self.handler.get_value().into_double().unwrap();
    }
}
