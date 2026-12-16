use std::sync::{Arc, atomic::{AtomicBool, AtomicUsize, Ordering}};

use napi::threadsafe_function::{ThreadsafeFunction, ThreadsafeFunctionCallMode};
use tracing::{Event, Subscriber, field::{Field, Visit}};
use tracing_subscriber::{Layer, layer::Context};

const QUEUE_LIMIT: usize = 128;
const NORMAL_LIMIT: usize = 112;

pub(super) type EventCallback = ThreadsafeFunction<DicomServiceEvent, (), DicomServiceEvent, napi::Status, true, false, QUEUE_LIMIT>;

#[napi(object)]
#[derive(Clone)]
pub struct DicomEventMetrics {
    pub pending: u32,
    pub dropped_normal: u32,
    pub dropped_critical: u32,
    pub callback_errors: u32,
}

#[napi(object)]
#[derive(Clone)]
pub struct DicomServiceEventData {
    pub source_line: Option<u32>,
    pub error_code: Option<String>,
    pub dicom_status: Option<u32>,
    pub pending: u32,
    pub dropped_normal: u32,
    pub dropped_critical: u32,
    pub callback_errors: u32,
}

#[napi(object)]
#[derive(Clone)]
pub struct DicomServiceEvent {
    pub schema_version: u32,
    pub event_id: String,
    pub occurred_at: String,
    pub service: String,
    pub component: String,
    pub level: String,
    pub event: String,
    pub correlation_id: Option<String>,
    pub transfer_id: String,
    pub data: DicomServiceEventData,
}

#[derive(Default)]
pub(super) struct EventMetrics {
    pending: AtomicUsize,
    dropped_normal: AtomicUsize,
    dropped_critical: AtomicUsize,
    callback_errors: AtomicUsize,
}

impl EventMetrics {
    fn reserve(&self, critical: bool) -> bool {
        let limit = if critical { QUEUE_LIMIT } else { NORMAL_LIMIT };
        if self.pending.fetch_update(Ordering::AcqRel, Ordering::Acquire, |pending| {
            (pending < limit).then_some(pending + 1)
        }).is_ok() {
            true
        } else {
            let dropped = if critical { &self.dropped_critical } else { &self.dropped_normal };
            dropped.fetch_add(1, Ordering::Relaxed);
            false
        }
    }

    pub(super) fn snapshot(&self) -> DicomEventMetrics {
        let count = |value: &AtomicUsize| value.load(Ordering::Relaxed).min(u32::MAX as usize) as u32;
        DicomEventMetrics {
            pending: count(&self.pending),
            dropped_normal: count(&self.dropped_normal),
            dropped_critical: count(&self.dropped_critical),
            callback_errors: count(&self.callback_errors),
        }
    }
}

#[derive(Clone)]
pub(super) struct EventSink {
    callback: Arc<EventCallback>,
    pub(super) metrics: Arc<EventMetrics>,
    correlation_id: Option<String>,
    transfer_id: String,
    debug: bool,
    closed: Arc<AtomicBool>,
}

impl EventSink {
    pub(super) fn new(callback: EventCallback, metrics: Arc<EventMetrics>, correlation_id: Option<String>, debug: bool) -> Self {
        Self { callback: Arc::new(callback), metrics, correlation_id, transfer_id: uuid::Uuid::new_v4().to_string(), debug, closed: Arc::new(AtomicBool::new(false)) }
    }

    pub(super) fn emit(&self, level: &str, component: &str, name: &str, source_line: Option<u32>) {
        self.emit_with_code(level, component, name, source_line, None);
    }

    pub(super) fn emit_with_code(&self, level: &str, component: &str, name: &str, source_line: Option<u32>, error_code: Option<&str>) {
        self.emit_event(level, component, name, source_line, error_code, None);
    }

    fn emit_event(&self, level: &str, component: &str, name: &str, source_line: Option<u32>, error_code: Option<&str>, dicom_status: Option<u32>) {
        let critical = matches!(level, "warn" | "error");
        if self.closed.load(Ordering::Acquire) {
            let dropped = if critical { &self.metrics.dropped_critical } else { &self.metrics.dropped_normal };
            dropped.fetch_add(1, Ordering::Relaxed);
            return;
        }
        if !self.metrics.reserve(critical) {
            return;
        }
        let metrics_snapshot = self.metrics.snapshot();
        let data = DicomServiceEventData {
            source_line,
            error_code: error_code.map(str::to_string),
            dicom_status,
            pending: metrics_snapshot.pending,
            dropped_normal: metrics_snapshot.dropped_normal,
            dropped_critical: metrics_snapshot.dropped_critical,
            callback_errors: metrics_snapshot.callback_errors,
        };
        let event = DicomServiceEvent {
            schema_version: 1,
            event_id: uuid::Uuid::new_v4().to_string(),
            occurred_at: chrono::Utc::now().to_rfc3339(),
            service: "storescu".into(),
            component: component.into(),
            level: level.into(),
            event: name.into(),
            correlation_id: self.correlation_id.clone(),
            transfer_id: self.transfer_id.clone(),
            data,
        };
        let metrics = self.metrics.clone();
        let status = self.callback.call_with_return_value(Ok(event), ThreadsafeFunctionCallMode::NonBlocking, move |result, _| {
            if result.is_err() {
                metrics.callback_errors.fetch_add(1, Ordering::Relaxed);
            }
            metrics.pending.fetch_sub(1, Ordering::AcqRel);
            Ok(())
        });
        if status != napi::Status::Ok {
            self.metrics.pending.fetch_sub(1, Ordering::AcqRel);
            let dropped = if critical { &self.metrics.dropped_critical } else { &self.metrics.dropped_normal };
            dropped.fetch_add(1, Ordering::Relaxed);
            self.closed.store(true, Ordering::Release);
        }
    }
}

#[derive(Default)]
struct ActionVisitor {
    action: Option<&'static str>,
    error_code: Option<&'static str>,
    dicom_status: Option<u32>,
}

impl Visit for ActionVisitor {
    fn record_debug(&mut self, _field: &Field, _value: &dyn std::fmt::Debug) {}

    fn record_u64(&mut self, field: &Field, value: u64) {
        if field.name() == "dicom_status" && value <= u16::MAX as u64 {
            self.dicom_status = Some(value as u32);
        }
    }

    fn record_str(&mut self, field: &Field, value: &str) {
        if field.name() == "action" {
            self.action = match value {
                "association.start" => Some("association.start"),
                "association.accepted" => Some("association.accepted"),
                "association.timeout" => Some("association.timeout"),
                "association.failed" => Some("association.failed"),
                "file.start" => Some("file.start"),
                "file.success" => Some("file.success"),
                "file.failed" => Some("file.failed"),
                "cstore.send" => Some("cstore.send"),
                "cstore.await_response" => Some("cstore.await_response"),
                "cstore.response" => Some("cstore.response"),
                _ => None,
            };
        } else if field.name() == "error_code" {
            self.error_code = match value {
                "ASSOCIATION_TIMEOUT" => Some("ASSOCIATION_TIMEOUT"),
                "ASSOCIATION_FAILED" => Some("ASSOCIATION_FAILED"),
                "C_STORE_TIMEOUT" => Some("C_STORE_TIMEOUT"),
                "C_STORE_FAILED" => Some("C_STORE_FAILED"),
                "S3_TIMEOUT" => Some("S3_TIMEOUT"),
                "S3_INTEGRITY_MISMATCH" => Some("S3_INTEGRITY_MISMATCH"),
                "S3_REQUEST_FAILED" => Some("S3_REQUEST_FAILED"),
                "PRESENTATION_CONTEXT_FAILED" => Some("PRESENTATION_CONTEXT_FAILED"),
                "NO_SUPPORTED_FILES" => Some("NO_SUPPORTED_FILES"),
                "TRANSFER_FAILED" => Some("TRANSFER_FAILED"),
                _ => None,
            };
        }
    }
}

impl<S: Subscriber> Layer<S> for EventSink {
    fn on_event(&self, event: &Event<'_>, _context: Context<'_, S>) {
        let metadata = event.metadata();
        let target = metadata.target();
        if !target.starts_with("dicom_ul") && !target.starts_with("node_dicom_rs::storescu") {
            return;
        }
        let level = match *metadata.level() {
            tracing::Level::ERROR => "error",
            tracing::Level::WARN => "warn",
            tracing::Level::INFO => "info",
            tracing::Level::DEBUG if self.debug => "debug",
            tracing::Level::TRACE if self.debug => "trace",
            _ => return,
        };
        let mut visitor = ActionVisitor::default();
        event.record(&mut visitor);
        self.emit_event(level, target, visitor.action.unwrap_or("native.trace"), metadata.line(), visitor.error_code, visitor.dicom_status);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn queue_reserves_capacity_for_critical_events() {
        let metrics = EventMetrics::default();
        for _ in 0..NORMAL_LIMIT {
            assert!(metrics.reserve(false));
        }
        assert!(!metrics.reserve(false));
        for _ in NORMAL_LIMIT..QUEUE_LIMIT {
            assert!(metrics.reserve(true));
        }
        assert!(!metrics.reserve(true));
        assert_eq!(metrics.dropped_normal.load(Ordering::Relaxed), 1);
        assert_eq!(metrics.dropped_critical.load(Ordering::Relaxed), 1);
    }
}