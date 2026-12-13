use super::*;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

struct CountingHandler {
    calls: Arc<AtomicUsize>,
    last_payload: std::sync::Mutex<Option<String>>,
}

impl EventHandler for CountingHandler {
    fn handle_event(&self, _event: &str, payload_json: &str) {
        self.calls.fetch_add(1, Ordering::SeqCst);
        *self.last_payload.lock().unwrap() = Some(payload_json.to_string());
    }
}

fn counting() -> (Arc<CountingHandler>, Arc<AtomicUsize>) {
    let calls = Arc::new(AtomicUsize::new(0));
    (
        Arc::new(CountingHandler {
            calls: calls.clone(),
            last_payload: std::sync::Mutex::new(None),
        }),
        calls,
    )
}

#[tokio::test]
async fn empty_table_does_not_call_the_builder() {
    let table = EventSubscribers::default();
    let called = Arc::new(AtomicBool::new(false));
    let flag = called.clone();
    table
        .deliver_with(HookEvent::TurnStart, move || {
            flag.store(true, Ordering::SeqCst);
            "{}".to_string()
        })
        .await;
    assert!(!called.load(Ordering::SeqCst));
}

#[tokio::test]
async fn a_subscriber_receives_only_its_event() {
    let (handler, calls) = counting();
    let table = EventSubscribers::from_subscribers(vec![Subscriber {
        plugin_name: Arc::from("watcher"),
        events: vec!["turn_start"],
        handler: handler.clone(),
    }]);

    let build_calls = Arc::new(AtomicUsize::new(0));
    let bc = build_calls.clone();
    table
        .deliver_with(HookEvent::TurnStart, move || {
            bc.fetch_add(1, Ordering::SeqCst);
            "payload".to_string()
        })
        .await;
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    assert_eq!(build_calls.load(Ordering::SeqCst), 1);
    assert_eq!(
        handler.last_payload.lock().unwrap().as_deref(),
        Some("payload")
    );

    let build_calls2 = Arc::new(AtomicUsize::new(0));
    let bc2 = build_calls2.clone();
    table
        .deliver_with(HookEvent::TurnEnd, move || {
            bc2.fetch_add(1, Ordering::SeqCst);
            "nope".to_string()
        })
        .await;
    assert_eq!(calls.load(Ordering::SeqCst), 1, "TurnEnd must not deliver");
    assert_eq!(build_calls2.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn two_subscribers_to_the_same_event_share_one_payload_build() {
    let (h1, c1) = counting();
    let (h2, c2) = counting();
    let table = EventSubscribers::from_subscribers(vec![
        Subscriber {
            plugin_name: Arc::from("a"),
            events: vec!["turn_start"],
            handler: h1.clone(),
        },
        Subscriber {
            plugin_name: Arc::from("b"),
            events: vec!["turn_start"],
            handler: h2.clone(),
        },
    ]);
    let build_calls = Arc::new(AtomicUsize::new(0));
    let bc = build_calls.clone();
    table
        .deliver_with(HookEvent::TurnStart, move || {
            bc.fetch_add(1, Ordering::SeqCst);
            "shared".to_string()
        })
        .await;
    assert_eq!(build_calls.load(Ordering::SeqCst), 1);
    assert_eq!(c1.load(Ordering::SeqCst), 1);
    assert_eq!(c2.load(Ordering::SeqCst), 1);
    assert_eq!(h1.last_payload.lock().unwrap().as_deref(), Some("shared"));
    assert_eq!(h2.last_payload.lock().unwrap().as_deref(), Some("shared"));
}

#[test]
fn subscriptions_are_sorted_by_plugin_and_event() {
    let (h, _) = counting();
    let table = EventSubscribers::from_subscribers(vec![Subscriber {
        plugin_name: Arc::from("zeta"),
        events: vec!["turn_end", "turn_start"],
        handler: h.clone(),
    }]);
    let subs = table.subscriptions();
    assert_eq!(subs.len(), 1);
    assert_eq!(subs[0].0, "zeta");
    assert_eq!(subs[0].1, vec!["turn_end", "turn_start"]);
}

#[test]
fn is_empty_reflects_the_table() {
    assert!(EventSubscribers::default().is_empty());
    let (h, _) = counting();
    let table = EventSubscribers::from_subscribers(vec![Subscriber {
        plugin_name: Arc::from("a"),
        events: vec!["turn_start"],
        handler: h,
    }]);
    assert!(!table.is_empty());
}

struct PanickingHandler;
impl EventHandler for PanickingHandler {
    fn handle_event(&self, _event: &str, _payload_json: &str) {
        panic!("boom");
    }
}

#[tokio::test]
async fn a_panicking_handler_does_not_stop_delivery_to_the_next_subscriber() {
    let (h2, c2) = counting();
    let table = EventSubscribers::from_subscribers(vec![
        Subscriber {
            plugin_name: Arc::from("bad"),
            events: vec!["turn_start"],
            handler: Arc::new(PanickingHandler),
        },
        Subscriber {
            plugin_name: Arc::from("good"),
            events: vec!["turn_start"],
            handler: h2,
        },
    ]);
    table
        .deliver_with(HookEvent::TurnStart, || "{}".to_string())
        .await;
    assert_eq!(
        c2.load(Ordering::SeqCst),
        1,
        "the healthy subscriber must still run"
    );
}
