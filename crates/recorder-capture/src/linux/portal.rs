//! Wayland screen/window capture through the xdg-desktop-portal ScreenCast
//! interface, receiving frames from the PipeWire stream it hands back.

use std::cell::Cell;
use std::collections::HashMap;
use std::os::fd::OwnedFd;
use std::rc::Rc;
use std::sync::{Mutex, Once, OnceLock};
use std::time::Duration;

use anyhow::Context;
use ashpd::desktop::screencast::{CursorMode, Screencast, SelectSourcesOptions, SourceType};
use ashpd::desktop::PersistMode;
use pipewire as pw;
use pw::spa;
use pw::spa::param::video::VideoFormat;
use recorder_core::SourceId;

use crate::convert::{to_rgba, PixelLayout};
use crate::{ThreadCtx, ThreadedSource};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PortalTarget {
    Monitor,
    Window,
}

/// Restore tokens per source, kept for the lifetime of the process so that
/// recreating a source (e.g. after a settings change) does not prompt again.
fn tokens() -> &'static Mutex<HashMap<SourceId, String>> {
    static TOKENS: OnceLock<Mutex<HashMap<SourceId, String>>> = OnceLock::new();
    TOKENS.get_or_init(Default::default)
}

pub(crate) fn start(
    id: SourceId,
    target: PortalTarget,
    show_cursor: bool,
) -> anyhow::Result<ThreadedSource> {
    // The portal dialog can block for as long as the user leaves it open, so
    // the thread is detached on drop; it notices the stop flag within ~100 ms.
    ThreadedSource::spawn("portal", false, move |ctx| {
        if let Err(e) = run(&ctx, id, target, show_cursor) {
            log::error!("portal screen capture failed: {e:#}");
            choices()
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(id, "Nothing shared (the prompt was cancelled or failed)".to_owned());
        }
    })
}

/// One runtime for all portal work, alive for the whole process. ashpd shares
/// a single D-Bus connection whose background tasks run on the runtime that
/// first created it; a per-capture runtime killed that connection when the
/// previous capture stopped, so a re-opened share prompt never got its answer.
fn runtime() -> anyhow::Result<&'static tokio::runtime::Runtime> {
    static RT: OnceLock<tokio::runtime::Runtime> = OnceLock::new();
    if let Some(rt) = RT.get() {
        return Ok(rt);
    }
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .thread_name("portal-rt")
        .enable_all()
        .build()
        .context("creating tokio runtime")?;
    Ok(RT.get_or_init(|| rt))
}

fn run(
    ctx: &ThreadCtx,
    id: SourceId,
    target: PortalTarget,
    show_cursor: bool,
) -> anyhow::Result<()> {
    let rt = runtime()?;

    let stop_ctx = ctx.clone();
    let opened = rt.block_on(async move {
        tokio::select! {
            r = open_portal(id, target, show_cursor) => Some(r),
            _ = wait_for_stop(&stop_ctx) => None,
        }
    });
    let Some(opened) = opened else { return Ok(()) };
    let (proxy, session, node_id, fd) = opened?;

    let result = run_pipewire(ctx, node_id, fd);

    // Close the portal session (stops the compositor's screencast indicator).
    rt.block_on(async {
        let _ = tokio::time::timeout(Duration::from_secs(2), session.close()).await;
    });
    drop(proxy);
    result
}

async fn wait_for_stop(ctx: &ThreadCtx) {
    while !ctx.stopped() {
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

type Opened = (
    Screencast,
    ashpd::desktop::Session<Screencast>,
    u32,
    OwnedFd,
);

async fn open_portal(
    id: SourceId,
    target: PortalTarget,
    show_cursor: bool,
) -> anyhow::Result<Opened> {
    let proxy = Screencast::new()
        .await
        .context("connecting to xdg-desktop-portal ScreenCast")?;

    let available_types = proxy
        .available_source_types()
        .await
        .unwrap_or(SourceType::MONITOR);
    let types = match target {
        PortalTarget::Window if available_types.contains(SourceType::WINDOW) => SourceType::WINDOW,
        PortalTarget::Window => {
            log::warn!("portal does not offer window capture; asking for a monitor instead");
            SourceType::MONITOR
        }
        PortalTarget::Monitor => SourceType::MONITOR,
    };
    let cursor_modes = proxy
        .available_cursor_modes()
        .await
        .unwrap_or(CursorMode::HIDDEN);
    let wanted = if show_cursor {
        CursorMode::EMBEDDED
    } else {
        CursorMode::HIDDEN
    };

    let session = proxy.create_session(Default::default()).await?;
    let token = tokens()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(&id)
        .cloned();
    let mut options = SelectSourcesOptions::default()
        .set_sources(types)
        .set_multiple(false)
        .set_persist_mode(PersistMode::Application)
        .set_restore_token(token.as_deref());
    if cursor_modes.contains(wanted) {
        options = options.set_cursor_mode(wanted);
    }
    proxy.select_sources(&session, options).await?.response()?;

    let streams = proxy
        .start(&session, None, Default::default())
        .await?
        .response()
        .context("screen cast was cancelled or refused")?;
    if let Some(t) = streams.restore_token() {
        tokens()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(id, t.to_owned());
    }
    let stream = streams
        .streams()
        .first()
        .cloned()
        .context("portal returned no streams")?;
    let fd = proxy
        .open_pipe_wire_remote(&session, Default::default())
        .await?;
    let desc = describe(&stream);
    log::info!("portal capture: {desc}");
    choices()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(id, desc);
    log::info!(
        "portal capture started: node {} size {:?}",
        stream.pipe_wire_node_id(),
        stream.size()
    );
    Ok((proxy, session, stream.pipe_wire_node_id(), fd))
}

fn pw_init() {
    static INIT: Once = Once::new();
    INIT.call_once(pw::init);
}

pub(crate) fn layout_for(format: VideoFormat) -> Option<PixelLayout> {
    let table = [
        (VideoFormat::RGBA, PixelLayout::Rgba),
        (VideoFormat::RGBx, PixelLayout::Rgbx),
        (VideoFormat::BGRA, PixelLayout::Bgra),
        (VideoFormat::BGRx, PixelLayout::Bgrx),
        (VideoFormat::ARGB, PixelLayout::Argb),
        (VideoFormat::xRGB, PixelLayout::Xrgb),
        (VideoFormat::ABGR, PixelLayout::Abgr),
        (VideoFormat::xBGR, PixelLayout::Xbgr),
        (VideoFormat::RGB, PixelLayout::Rgb),
        (VideoFormat::BGR, PixelLayout::Bgr),
    ];
    table.iter().find(|(f, _)| *f == format).map(|(_, l)| *l)
}

struct UserData {
    format: spa::param::video::VideoInfoRaw,
    ctx: ThreadCtx,
    /// Set on every format change; cleared (and logged) when the first frame
    /// in the new format arrives, so a stalled stream shows up in the log.
    awaiting_frame: bool,
}

/// Buffer requirements sent back after each format change. Some compositors
/// (e.g. xdg-desktop-portal-hyprland) wait for this answer after the shared
/// window is resized and stop delivering frames without it.
fn buffers_param() -> anyhow::Result<Vec<u8>> {
    use pw::spa::pod::{ChoiceValue, Object, Property, PropertyFlags, Value};
    use pw::spa::sys as spa_sys;
    use pw::spa::utils::{Choice, ChoiceEnum, ChoiceFlags};
    let data_types = (1i32 << spa_sys::SPA_DATA_MemPtr) | (1i32 << spa_sys::SPA_DATA_MemFd);
    let obj = Object {
        type_: spa_sys::SPA_TYPE_OBJECT_ParamBuffers,
        id: spa_sys::SPA_PARAM_Buffers,
        properties: vec![
            Property {
                key: spa_sys::SPA_PARAM_BUFFERS_buffers,
                flags: PropertyFlags::empty(),
                value: Value::Choice(ChoiceValue::Int(Choice(
                    ChoiceFlags::empty(),
                    ChoiceEnum::Range { default: 8, min: 2, max: 16 },
                ))),
            },
            Property {
                key: spa_sys::SPA_PARAM_BUFFERS_blocks,
                flags: PropertyFlags::empty(),
                value: Value::Int(1),
            },
            Property {
                key: spa_sys::SPA_PARAM_BUFFERS_dataType,
                flags: PropertyFlags::empty(),
                value: Value::Choice(ChoiceValue::Int(Choice(
                    ChoiceFlags::empty(),
                    ChoiceEnum::Flags { default: data_types, flags: vec![data_types] },
                ))),
            },
        ],
    };
    let values = pw::spa::pod::serialize::PodSerializer::serialize(
        std::io::Cursor::new(Vec::new()),
        &pw::spa::pod::Value::Object(obj),
    )
    .map_err(|e| anyhow::anyhow!("serializing buffers pod: {e:?}"))?
    .0
    .into_inner();
    Ok(values)
}

fn format_param() -> anyhow::Result<Vec<u8>> {
    let obj = pw::spa::pod::object!(
        pw::spa::utils::SpaTypes::ObjectParamFormat,
        pw::spa::param::ParamType::EnumFormat,
        pw::spa::pod::property!(
            pw::spa::param::format::FormatProperties::MediaType,
            Id,
            pw::spa::param::format::MediaType::Video
        ),
        pw::spa::pod::property!(
            pw::spa::param::format::FormatProperties::MediaSubtype,
            Id,
            pw::spa::param::format::MediaSubtype::Raw
        ),
        pw::spa::pod::property!(
            pw::spa::param::format::FormatProperties::VideoFormat,
            Choice,
            Enum,
            Id,
            VideoFormat::BGRx,
            VideoFormat::BGRx,
            VideoFormat::BGRA,
            VideoFormat::RGBx,
            VideoFormat::RGBA,
            VideoFormat::xRGB,
            VideoFormat::ARGB,
            VideoFormat::xBGR,
            VideoFormat::ABGR,
            VideoFormat::RGB,
            VideoFormat::BGR,
        ),
        pw::spa::pod::property!(
            pw::spa::param::format::FormatProperties::VideoSize,
            Choice,
            Range,
            Rectangle,
            pw::spa::utils::Rectangle {
                width: 1920,
                height: 1080
            },
            pw::spa::utils::Rectangle {
                width: 1,
                height: 1
            },
            pw::spa::utils::Rectangle {
                width: 8192,
                height: 8192
            }
        ),
        pw::spa::pod::property!(
            pw::spa::param::format::FormatProperties::VideoFramerate,
            Choice,
            Range,
            Fraction,
            pw::spa::utils::Fraction { num: 60, denom: 1 },
            pw::spa::utils::Fraction { num: 0, denom: 1 },
            pw::spa::utils::Fraction {
                num: 1000,
                denom: 1
            }
        ),
    );
    let values = pw::spa::pod::serialize::PodSerializer::serialize(
        std::io::Cursor::new(Vec::new()),
        &pw::spa::pod::Value::Object(obj),
    )
    .map_err(|e| anyhow::anyhow!("serializing format pod: {e:?}"))?
    .0
    .into_inner();
    Ok(values)
}

fn run_pipewire(ctx: &ThreadCtx, node_id: u32, fd: OwnedFd) -> anyhow::Result<()> {
    pw_init();
    let mainloop = pw::main_loop::MainLoopBox::new(None)?;
    let context = pw::context::ContextBox::new(mainloop.loop_(), None)?;
    let core = context.connect_fd(fd, None)?;

    let stream = pw::stream::StreamBox::new(
        &core,
        "recorder-capture",
        pw::properties::properties! {
            *pw::keys::MEDIA_TYPE => "Video",
            *pw::keys::MEDIA_CATEGORY => "Capture",
            *pw::keys::MEDIA_ROLE => "Screen",
        },
    )?;

    let ended = Rc::new(Cell::new(false));
    let ended_cb = ended.clone();
    let _listener = stream
        .add_local_listener_with_user_data(UserData {
            format: Default::default(),
            ctx: ctx.clone(),
            awaiting_frame: true,
        })
        .state_changed(move |_, _, old, new| {
            log::debug!("portal stream state {old:?} -> {new:?}");
            match new {
                pw::stream::StreamState::Error(e) => {
                    log::error!("PipeWire stream error: {e}");
                    ended_cb.set(true);
                }
                pw::stream::StreamState::Unconnected => ended_cb.set(true),
                _ => {}
            }
        })
        .param_changed(|stream, ud, id, param| {
            let Some(param) = param else { return };
            if id != pw::spa::param::ParamType::Format.as_raw() {
                return;
            }
            let Ok((media_type, media_subtype)) = pw::spa::param::format_utils::parse_format(param)
            else {
                return;
            };
            if media_type != pw::spa::param::format::MediaType::Video
                || media_subtype != pw::spa::param::format::MediaSubtype::Raw
            {
                return;
            }
            if let Err(e) = ud.format.parse(param) {
                log::error!("failed to parse PipeWire video format: {e:?}");
                return;
            }
            log::info!(
                "portal stream format {:?} {}x{}",
                ud.format.format(),
                ud.format.size().width,
                ud.format.size().height
            );
            ud.awaiting_frame = true;
            match buffers_param() {
                Ok(bytes) => match spa::pod::Pod::from_bytes(&bytes) {
                    Some(pod) => {
                        if let Err(e) = stream.update_params(&mut [pod]) {
                            log::warn!("could not answer the new stream format: {e}");
                        }
                    }
                    None => log::warn!("invalid buffers pod"),
                },
                Err(e) => log::warn!("{e:?}"),
            }
        })
        .process(|stream, ud| {
            let Some(mut buffer) = stream.dequeue_buffer() else {
                return;
            };
            let datas = buffer.datas_mut();
            let Some(d) = datas.first_mut() else { return };
            let (offset, size, stride) = {
                let c = d.chunk();
                (c.offset() as usize, c.size() as usize, c.stride())
            };
            let size_info = ud.format.size();
            let (w, h) = (size_info.width, size_info.height);
            let Some(layout) = layout_for(ud.format.format()) else {
                return;
            };
            if size == 0 || w == 0 || h == 0 {
                return;
            }
            let Some(bytes) = d.data() else { return };
            let end = (offset + size).min(bytes.len());
            if offset >= end {
                return;
            }
            let stride = if stride > 0 { stride as usize } else { 0 };
            if let Some(rgba) = to_rgba(&bytes[offset..end], w, h, stride, layout) {
                if ud.awaiting_frame {
                    ud.awaiting_frame = false;
                    log::info!("portal stream: frames flowing at {w}x{h}");
                }
                ud.ctx.publish(w, h, rgba);
            }
        })
        .register()?;

    let values = format_param()?;
    let mut params = [spa::pod::Pod::from_bytes(&values).context("building format pod")?];
    stream.connect(
        spa::utils::Direction::Input,
        Some(node_id),
        pw::stream::StreamFlags::AUTOCONNECT | pw::stream::StreamFlags::MAP_BUFFERS,
        &mut params,
    )?;

    // state_changed only fires on transitions, so `ended` means the stream
    // errored or fell back to Unconnected (e.g. the user stopped sharing).
    while !ctx.stopped() && !ended.get() {
        mainloop
            .loop_()
            .iterate(pw::loop_::Timeout::Finite(Duration::from_millis(100)));
    }
    if ended.get() {
        log::info!("portal stream ended");
    }
    let _ = stream.disconnect();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn spa_formats_map_to_layouts() {
        assert_eq!(layout_for(VideoFormat::BGRx), Some(PixelLayout::Bgrx));
        assert_eq!(layout_for(VideoFormat::RGBA), Some(PixelLayout::Rgba));
        assert_eq!(layout_for(VideoFormat::I420), None);
    }

    #[test]
    fn format_pod_serializes() {
        assert!(!format_param().unwrap().is_empty());
    }

    #[test]
    fn buffers_pod_serializes() {
        let bytes = buffers_param().unwrap();
        assert!(spa::pod::Pod::from_bytes(&bytes).is_some());
    }
}

#[cfg(test)]
mod live_tests {
    use super::*;

    /// Queries the ScreenCast portal without opening a dialog:
    /// `cargo test -- --ignored portal_live`.
    #[test]
    #[ignore]
    fn portal_live_properties() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            let proxy = Screencast::new().await.unwrap();
            let types = proxy.available_source_types().await.unwrap();
            let cursors = proxy.available_cursor_modes().await.unwrap();
            eprintln!(
                "portal v{} types {types:?} cursor modes {cursors:?}",
                proxy.version()
            );
            assert!(types.contains(SourceType::MONITOR));
        });
    }
}

/// Forget the remembered screen-share choice for `id`, so the next capture
/// start shows the desktop's share prompt again.
pub fn forget_selection(id: SourceId) {
    tokens().lock().unwrap_or_else(|e| e.into_inner()).remove(&id);
    choices().lock().unwrap_or_else(|e| e.into_inner()).remove(&id);
}

/// What the user picked in the share prompt, per source, for display.
fn choices() -> &'static Mutex<HashMap<SourceId, String>> {
    static CHOICES: OnceLock<Mutex<HashMap<SourceId, String>>> = OnceLock::new();
    CHOICES.get_or_init(Default::default)
}

/// Human-readable description of the shared stream, e.g.
/// "Screen: DP-1 (2560×1440)" or "Window (1280×720)".
fn describe(stream: &ashpd::desktop::screencast::Stream) -> String {
    let size = stream.size().map(|(w, h)| format!(" ({w}×{h})")).unwrap_or_default();
    match stream.source_type() {
        Some(t) if t.contains(SourceType::WINDOW) => format!("Window{size}"),
        Some(t) if t.contains(SourceType::VIRTUAL) => format!("Virtual screen{size}"),
        _ => match stream.position().and_then(|(x, y)| super::x11::monitor_at(x, y)) {
            Some(name) => format!("Screen: {name}{size}"),
            None => format!("Screen{size}"),
        },
    }
}

/// What is being shared for source `id`, once the share prompt was answered.
pub fn current_selection(id: SourceId) -> Option<String> {
    choices().lock().unwrap_or_else(|e| e.into_inner()).get(&id).cloned()
}
