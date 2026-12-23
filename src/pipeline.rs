//! GStreamer pipelines built from a launch description: the named elements
//! taken out of them, and a start that leaves nothing half running.

use anyhow::anyhow;
use gstreamer as gst;
use gstreamer::prelude::*;

/// The pipeline `desc` describes. Initializes GStreamer on first use.
pub fn parse(desc: &str) -> anyhow::Result<gst::Pipeline> {
    gst::init()?;
    #[expect(clippy::disallowed_methods, reason = "the owner")]
    let element = gst::parse::launch(desc)?;
    element.downcast::<gst::Pipeline>().map_err(|_| anyhow!("not a pipeline: {desc}"))
}

/// The element `bin`'s description named `name`, as `T`.
pub fn element<T: IsA<gst::Element>>(bin: &impl IsA<gst::Bin>, name: &str) -> anyhow::Result<T> {
    bin.by_name(name)
        .and_then(|e| e.downcast::<T>().ok())
        .ok_or_else(|| anyhow!("no {name} element of that kind"))
}

/// Start `pipeline`. On failure it is back at NULL, so dropping it releases
/// its devices, and the error is the one an element posted when it has one.
pub fn play(pipeline: &gst::Pipeline) -> anyhow::Result<()> {
    if pipeline.set_state(gst::State::Playing).is_ok() {
        return Ok(());
    }
    // NULL flushes the bus: read the reason first.
    let reason = error(pipeline, gst::ClockTime::ZERO);
    let _ = pipeline.set_state(gst::State::Null);
    Err(reason.map_or_else(|| anyhow!("the pipeline did not start"), anyhow::Error::from))
}

/// The first error an element of `pipeline` posted, waiting up to `wait` for one.
pub fn error(pipeline: &gst::Pipeline, wait: gst::ClockTime) -> Option<gst::glib::Error> {
    let bus = pipeline.bus()?;
    // gstreamer-rs's timed_pop_filtered gives up on a zero wait before looking.
    let message = if wait.is_zero() {
        bus.pop_filtered(&[gst::MessageType::Error])
    } else {
        bus.timed_pop_filtered(wait, &[gst::MessageType::Error])
    }?;
    match message.view() {
        gst::MessageView::Error(e) => Some(e.error()),
        _ => None,
    }
}

/// Takes `elements`, which feed `pad` of `mixer`, out of a playing `pipeline`.
/// A pad off tells them to stop; one gone is an error to them, which ends the
/// whole pipeline.
pub fn unplug(pipeline: &gst::Pipeline, mixer: &gst::Element, pad: &gst::Pad, elements: &[gst::Element]) -> anyhow::Result<()> {
    pad.set_active(false)?;
    for element in elements {
        element.set_state(gst::State::Null)?;
    }
    pipeline.remove_many(elements)?;
    mixer.release_request_pad(pad);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn failed_start_returns_to_null() {
        // filesrc fails READY -> PAUSED on a missing file; the pipeline has reached READY by then.
        let pipeline = parse("filesrc name=src location=/nonexistent/biglace ! fakesink").unwrap();
        let error = play(&pipeline).unwrap_err();
        let kind = error.downcast_ref::<gst::glib::Error>().and_then(|e| e.kind::<gst::ResourceError>());
        assert_eq!(kind, Some(gst::ResourceError::NotFound), "{error}");
        assert_eq!(pipeline.current_state(), gst::State::Null);
        let _: gst::Element = element(&pipeline, "src").unwrap();
    }

    #[test]
    fn missing_or_mistyped_element_fails() {
        let pipeline = parse("fakesrc name=src ! fakesink name=sink").unwrap();
        assert!(element::<gst::Element>(&pipeline, "nothing").is_err());
        assert!(element::<gst::Bin>(&pipeline, "sink").is_err());
        assert!(parse("no-such-element-biglace").is_err());
    }
}
