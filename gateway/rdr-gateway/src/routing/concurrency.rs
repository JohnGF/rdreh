use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use tracing::warn;

#[derive(Clone)]
pub struct ProviderLimiter {
    semaphores: Arc<Mutex<HashMap<String, Arc<Semaphore>>>>,
}

impl Default for ProviderLimiter {
    fn default() -> Self {
        Self::new()
    }
}

impl ProviderLimiter {
    pub fn new() -> Self {
        let mut map = HashMap::new();
        // Provider default concurrency limits:
        map.insert("DeepSeek Direct".to_string(), Arc::new(Semaphore::new(3)));
        map.insert("Google AI Studio (Paid)".to_string(), Arc::new(Semaphore::new(5)));
        map.insert("Google AI Studio (Free)".to_string(), Arc::new(Semaphore::new(2)));
        map.insert("Groq Cloud".to_string(), Arc::new(Semaphore::new(2)));
        map.insert("OpenRouter".to_string(), Arc::new(Semaphore::new(4)));

        Self {
            semaphores: Arc::new(Mutex::new(map)),
        }
    }

    fn get_semaphore(&self, provider: &str) -> Arc<Semaphore> {
        let mut map = self.semaphores.lock().unwrap();
        map.entry(provider.to_string())
            .or_insert_with(|| Arc::new(Semaphore::new(4)))
            .clone()
    }

    /// Attempts to immediately acquire a concurrency permit without waiting.
    /// Useful for failover: if DeepSeek queue is full, immediately failover to Gemini.
    pub fn try_acquire(&self, provider: &str) -> Option<OwnedSemaphorePermit> {
        let sem = self.get_semaphore(provider);
        sem.try_acquire_owned().ok()
    }

    /// Acquires a concurrency permit, waiting up to `timeout_dur`.
    pub async fn acquire_timeout(
        &self,
        provider: &str,
        timeout_dur: Duration,
    ) -> Result<OwnedSemaphorePermit, ()> {
        let sem = self.get_semaphore(provider);
        match tokio::time::timeout(timeout_dur, sem.acquire_owned()).await {
            Ok(Ok(permit)) => Ok(permit),
            Ok(Err(_)) => {
                warn!("Semaphore closed for provider [{}]", provider);
                Err(())
            }
            Err(_) => Err(()), // timed out
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn test_concurrency_limiting() {
        let limiter = ProviderLimiter::new();
        let p1 = limiter.try_acquire("Groq Cloud").expect("permit 1");
        let _p2 = limiter.try_acquire("Groq Cloud").expect("permit 2");
        let p3 = limiter.try_acquire("Groq Cloud");
        assert!(p3.is_none(), "Groq Cloud only allows 2 concurrent connections");

        drop(p1);
        let p4 = limiter.try_acquire("Groq Cloud");
        assert!(p4.is_some(), "Permit returned upon drop");
    }
}
