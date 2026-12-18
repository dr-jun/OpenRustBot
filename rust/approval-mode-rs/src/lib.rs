//! JS bindings for `packages/phone-protocol/src/approval-mode.ts`: generated from the signatures in `port.rs` by rust-anything.
//! Regenerate with `rust-anything refresh` after changing them.

use napi_derive::napi;

pub mod js;
pub mod port;
pub mod wire;

#[allow(unused_imports)]
use serde_json::Value;
pub mod utf16;

fn panic_message(payload: &(dyn std::any::Any + Send)) -> String {
    payload
        .downcast_ref::<&str>()
        .map(|s| (*s).to_string())
        .or_else(|| payload.downcast_ref::<String>().cloned())
        .unwrap_or_else(|| "unknown panic".into())
}

#[allow(dead_code)]
fn run<T>(f: impl FnOnce() -> Result<T, String>) -> napi::Result<T> {
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(f)) {
        Ok(result) => result.map_err(napi::Error::from_reason),
        Err(payload) => Err(napi::Error::from_reason(format!(
            "Rust panic: {}",
            panic_message(&*payload)
        ))),
    }
}

/// `levelWithin`.
#[napi(js_name = "levelWithin")]
pub fn level_within(level: String, limit: String) -> napi::Result<bool> {
    run(move || {
        let level = crate::js::from_json(&level)?;
        let limit = crate::js::from_json(&limit)?;
        let out = port::level_within(level, limit)?;
        Ok(out)
    })
}

/// `supportsApprovalMode`.
#[napi(js_name = "supportsApprovalMode")]
pub fn supports_approval_mode(driver_kind: Option<String>, mode: String) -> napi::Result<bool> {
    run(move || {
        let mode = crate::js::from_json(&mode)?;
        let out = port::supports_approval_mode(driver_kind, mode)?;
        Ok(out)
    })
}

/// `modelSwitchNeedsAsk`.
#[napi(js_name = "modelSwitchNeedsAsk")]
pub fn model_switch_needs_ask(
    mode: String,
    from_driver: Option<String>,
    to_driver: Option<String>,
) -> napi::Result<bool> {
    run(move || {
        let mode = crate::js::from_json(&mode)?;
        let out = port::model_switch_needs_ask(mode, from_driver, to_driver)?;
        Ok(out)
    })
}

/// `hasNativeAutoReview`.
#[napi(js_name = "hasNativeAutoReview")]
pub fn has_native_auto_review(driver_kind: Option<String>) -> napi::Result<bool> {
    run(move || {
        let out = port::has_native_auto_review(driver_kind)?;
        Ok(out)
    })
}

/// `threadApproval`.
#[napi(js_name = "threadApproval")]
pub fn thread_approval(thread: String, bot: String) -> napi::Result<String> {
    run(move || {
        let thread = crate::js::from_json(&thread)?;
        let bot = crate::js::from_json(&bot)?;
        let out = port::thread_approval(thread, bot)?;
        crate::js::to_json(&out)
    })
}

/// `approvalModeWidens`.
#[napi(js_name = "approvalModeWidens")]
pub fn approval_mode_widens(from: String, to: String) -> napi::Result<bool> {
    run(move || {
        let from = crate::js::from_json(&from)?;
        let to = crate::js::from_json(&to)?;
        let out = port::approval_mode_widens(from, to)?;
        Ok(out)
    })
}

/// `isApprovalMode`.
#[napi(js_name = "isApprovalMode")]
pub fn is_approval_mode(value: String) -> napi::Result<bool> {
    run(move || {
        let value = crate::js::from_json(&value)?;
        let out = port::is_approval_mode(value)?;
        Ok(out)
    })
}

/// `setDefaultApprovalMode`.
#[napi(js_name = "setDefaultApprovalMode")]
pub fn set_default_approval_mode(mode: String) -> napi::Result<()> {
    run(move || {
        let mode = crate::js::from_json(&mode)?;
        port::set_default_approval_mode(mode)?;
        Ok(())
    })
}

/// `approvalModeFor`.
#[napi(js_name = "approvalModeFor")]
pub fn approval_mode_for(bot: String) -> napi::Result<String> {
    run(move || {
        let bot = crate::js::from_json(&bot)?;
        let out = port::approval_mode_for(bot)?;
        crate::js::to_json(&out)
    })
}

/// `isEmergencyApprovalDowngrade`.
#[napi(js_name = "isEmergencyApprovalDowngrade")]
pub fn is_emergency_approval_downgrade(current: String, next: String) -> napi::Result<bool> {
    run(move || {
        let current = crate::js::from_json(&current)?;
        let next = crate::js::from_json(&next)?;
        let out = port::is_emergency_approval_downgrade(current, next)?;
        Ok(out)
    })
}

// ---- the binary wire ------------------------------------------------------------------------

type WireBuffers = (
    napi::bindgen_prelude::Uint8Array,
    napi::bindgen_prelude::Uint8Array,
    napi::bindgen_prelude::Uint32Array,
);

thread_local! {
    static WIRE: std::cell::RefCell<Option<WireBuffers>> = const { std::cell::RefCell::new(None) };
    static PENDING: std::cell::RefCell<Vec<u8>> = const { std::cell::RefCell::new(Vec::new()) };
    static SCRATCH: std::cell::RefCell<Vec<u8>> = const { std::cell::RefCell::new(Vec::new()) };
}

/// Registers the argument, result and argument-length buffers `index.cjs` uses.
#[napi(js_name = "rustAnythingWireInit")]
pub fn rust_anything_wire_init(
    input: napi::bindgen_prelude::Uint8Array,
    output: napi::bindgen_prelude::Uint8Array,
    len: napi::bindgen_prelude::Uint32Array,
) {
    WIRE.with(|w| *w.borrow_mut() = Some((input, output, len)));
}

/// Copies a result that did not fit into the (now larger) result buffer.
#[napi(js_name = "rustAnythingWireFlush")]
pub fn rust_anything_wire_flush() -> f64 {
    let bytes = PENDING.with(|p| std::mem::take(&mut *p.borrow_mut()));
    WIRE.with(|w| {
        let mut w = w.borrow_mut();
        let Some((_, output, _)) = w.as_mut() else {
            return -1.0;
        };
        // SAFETY: the call is synchronous; JS does not touch `output` until it returns.
        let out = unsafe { output.as_mut() };
        let n = bytes.len().min(out.len());
        out[..n].copy_from_slice(&bytes[..n]);
        n as f64
    })
}

/// Reads the argument bytes (`wLen[0]` of them), runs `f`, and writes its result; a negative
/// return is the size of a result that did not fit, kept for `rustAnythingWireFlush`.
fn wire_io(
    f: impl FnOnce(&mut wire::Reader, &mut wire::Writer) -> Result<(), String>,
) -> napi::Result<f64> {
    WIRE.with(|cell| {
        let mut guard = cell.borrow_mut();
        let Some((input, output, len)) = guard.as_mut() else {
            return Err(napi::Error::from_reason(
                "rust-anything: the wire buffers are not registered",
            ));
        };
        let len = (len.first().copied().unwrap_or(0) as usize).min(input.len());
        let mut w = wire::Writer(SCRATCH.with(|s| std::mem::take(&mut *s.borrow_mut())));
        w.0.clear();
        let result = run(|| f(&mut wire::Reader::new(&input[..len]), &mut w));
        let keep = |w: wire::Writer| SCRATCH.with(|s| *s.borrow_mut() = w.0);
        match result {
            // A result of another shape than the TS type: JS runs the call through JSON.
            Err(e) if e.reason.starts_with(wire::MISMATCH) => {
                keep(w);
                return Ok(f64::NAN);
            }
            Err(e) => {
                keep(w);
                let mut m = wire::Writer::default();
                m.string16(&e.reason);
                // SAFETY: the call is synchronous; JS does not touch `output` until it returns.
                let out = unsafe { output.as_mut() };
                if m.0.len() > out.len() {
                    return Err(e);
                }
                out[..m.0.len()].copy_from_slice(&m.0);
                return Ok(f64::INFINITY);
            }
            Ok(()) => {}
        }
        // SAFETY: the call is synchronous; JS does not touch `output` until it returns.
        let out = unsafe { output.as_mut() };
        let n = w.0.len();
        if n > out.len() {
            PENDING.with(|p| *p.borrow_mut() = w.0);
            return Ok(-(n as f64));
        }
        out[..n].copy_from_slice(&w.0);
        keep(w);
        Ok(n as f64)
    })
}

static S_LEVEL_WITHIN_0: wire::Schema = wire::Schema::Dyn;
static S_LEVEL_WITHIN_1: wire::Schema = wire::Schema::Dyn;

/// `levelWithin` over the binary wire.
#[napi(js_name = "levelWithinWire")]
pub fn level_within_wire() -> napi::Result<f64> {
    wire_io(|r, w| {
        let level: serde_json::Value = wire::read_value(r, &S_LEVEL_WITHIN_0)?;
        let limit: serde_json::Value = wire::read_value(r, &S_LEVEL_WITHIN_1)?;
        let out = &port::level_within(level, limit)?;
        w.bool(*out);
        Ok(())
    })
}

static S_SUPPORTS_APPROVAL_MODE_1: wire::Schema = wire::Schema::Dyn;

/// `supportsApprovalMode` over the binary wire.
#[napi(js_name = "supportsApprovalModeWire")]
pub fn supports_approval_mode_wire() -> napi::Result<f64> {
    wire_io(|r, w| {
        let driver_kind: Option<String> = r.opt_js(|r| r.string16())?;
        let mode: serde_json::Value = wire::read_value(r, &S_SUPPORTS_APPROVAL_MODE_1)?;
        let out = &port::supports_approval_mode(driver_kind, mode)?;
        w.bool(*out);
        Ok(())
    })
}

static S_MODEL_SWITCH_NEEDS_ASK_0: wire::Schema = wire::Schema::Dyn;

/// `modelSwitchNeedsAsk` over the binary wire.
#[napi(js_name = "modelSwitchNeedsAskWire")]
pub fn model_switch_needs_ask_wire() -> napi::Result<f64> {
    wire_io(|r, w| {
        let mode: serde_json::Value = wire::read_value(r, &S_MODEL_SWITCH_NEEDS_ASK_0)?;
        let from_driver: Option<String> = r.opt_js(|r| r.string16())?;
        let to_driver: Option<String> = r.opt_js(|r| r.string16())?;
        let out = &port::model_switch_needs_ask(mode, from_driver, to_driver)?;
        w.bool(*out);
        Ok(())
    })
}

/// `hasNativeAutoReview` over the binary wire.
#[napi(js_name = "hasNativeAutoReviewWire")]
pub fn has_native_auto_review_wire() -> napi::Result<f64> {
    wire_io(|r, w| {
        let driver_kind: Option<String> = r.opt_js(|r| r.string16())?;
        let out = &port::has_native_auto_review(driver_kind)?;
        w.bool(*out);
        Ok(())
    })
}

static S_THREAD_APPROVAL_0: wire::Schema = wire::Schema::Dyn;
static S_THREAD_APPROVAL_1: wire::Schema = wire::Schema::Dyn;
static S_THREAD_APPROVAL_OUT: wire::Schema = wire::Schema::Obj(&[
    ("approvalMode", wire::Schema::Dyn),
    ("autoApprove", wire::Schema::OptJs(&wire::Schema::Bool)),
    (
        "alwaysAllow",
        wire::Schema::OptJs(&wire::Schema::List(&wire::Schema::Str16)),
    ),
]);

/// `threadApproval` over the binary wire.
#[napi(js_name = "threadApprovalWire")]
pub fn thread_approval_wire() -> napi::Result<f64> {
    wire_io(|r, w| {
        let thread: serde_json::Value = wire::read_value(r, &S_THREAD_APPROVAL_0)?;
        let bot: serde_json::Value = wire::read_value(r, &S_THREAD_APPROVAL_1)?;
        let out = &port::thread_approval(thread, bot)?;
        wire::write_value(w, out, &S_THREAD_APPROVAL_OUT)?;
        Ok(())
    })
}

static S_APPROVAL_MODE_WIDENS_0: wire::Schema = wire::Schema::Dyn;
static S_APPROVAL_MODE_WIDENS_1: wire::Schema = wire::Schema::Dyn;

/// `approvalModeWidens` over the binary wire.
#[napi(js_name = "approvalModeWidensWire")]
pub fn approval_mode_widens_wire() -> napi::Result<f64> {
    wire_io(|r, w| {
        let from: serde_json::Value = wire::read_value(r, &S_APPROVAL_MODE_WIDENS_0)?;
        let to: serde_json::Value = wire::read_value(r, &S_APPROVAL_MODE_WIDENS_1)?;
        let out = &port::approval_mode_widens(from, to)?;
        w.bool(*out);
        Ok(())
    })
}

static S_IS_APPROVAL_MODE_0: wire::Schema = wire::Schema::Dyn;

/// `isApprovalMode` over the binary wire.
#[napi(js_name = "isApprovalModeWire")]
pub fn is_approval_mode_wire() -> napi::Result<f64> {
    wire_io(|r, w| {
        let value: serde_json::Value = wire::read_value(r, &S_IS_APPROVAL_MODE_0)?;
        let out = &port::is_approval_mode(value)?;
        wire::write_dyn(w, &serde_json::to_value(out).map_err(|e| e.to_string())?);
        Ok(())
    })
}

static S_SET_DEFAULT_APPROVAL_MODE_0: wire::Schema = wire::Schema::Dyn;

/// `setDefaultApprovalMode` over the binary wire.
#[napi(js_name = "setDefaultApprovalModeWire")]
pub fn set_default_approval_mode_wire() -> napi::Result<f64> {
    wire_io(|r, _w| {
        let mode: serde_json::Value = wire::read_value(r, &S_SET_DEFAULT_APPROVAL_MODE_0)?;
        let () = port::set_default_approval_mode(mode)?;
        Ok(())
    })
}

static S_APPROVAL_MODE_FOR_0: wire::Schema = wire::Schema::Dyn;
static S_APPROVAL_MODE_FOR_OUT: wire::Schema = wire::Schema::Dyn;

/// `approvalModeFor` over the binary wire.
#[napi(js_name = "approvalModeForWire")]
pub fn approval_mode_for_wire() -> napi::Result<f64> {
    wire_io(|r, w| {
        let bot: serde_json::Value = wire::read_value(r, &S_APPROVAL_MODE_FOR_0)?;
        let out = &port::approval_mode_for(bot)?;
        wire::write_value(w, out, &S_APPROVAL_MODE_FOR_OUT)?;
        Ok(())
    })
}

static S_IS_EMERGENCY_APPROVAL_DOWNGRADE_0: wire::Schema = wire::Schema::Dyn;
static S_IS_EMERGENCY_APPROVAL_DOWNGRADE_1: wire::Schema = wire::Schema::Dyn;

/// `isEmergencyApprovalDowngrade` over the binary wire.
#[napi(js_name = "isEmergencyApprovalDowngradeWire")]
pub fn is_emergency_approval_downgrade_wire() -> napi::Result<f64> {
    wire_io(|r, w| {
        let current: serde_json::Value = wire::read_value(r, &S_IS_EMERGENCY_APPROVAL_DOWNGRADE_0)?;
        let next: serde_json::Value = wire::read_value(r, &S_IS_EMERGENCY_APPROVAL_DOWNGRADE_1)?;
        let out = &port::is_emergency_approval_downgrade(current, next)?;
        w.bool(*out);
        Ok(())
    })
}
