//! cpal-based capture (input devices, WASAPI loopback on Windows) and
//! playback (monitoring output).

use std::str::FromStr;

use anyhow::{anyhow, bail, Context};
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{Device, FromSample, SampleFormat, SizedSample, StreamConfig};
use recorder_core::{AudioFormat, AudioSource, DeviceInfo};
use ringbuf::traits::Consumer;

use crate::dsp::Resampler;
use crate::ring::{push_frames, sample_ring, RingSource, SampleCons, SampleProd, RING_SECONDS};

/// Keeps a cpal stream alive. cpal streams are `Send` on every host cpal
/// supports (enforced by cpal's `assert_stream_send!`).
pub struct StreamGuard(#[allow(dead_code)] cpal::Stream);

pub type CpalSource = RingSource<StreamGuard>;

fn device_name(d: &Device) -> String {
    d.description().map(|x| x.name().to_string()).unwrap_or_else(|_| d.to_string())
}

fn device_id(d: &Device) -> String {
    d.id().map(|i| i.to_string()).unwrap_or_else(|_| device_name(d))
}

fn list(input: bool) -> Vec<DeviceInfo> {
    let host = cpal::default_host();
    let devs = if input { host.input_devices() } else { host.output_devices() };
    match devs {
        Ok(it) => it.map(|d| DeviceInfo { id: device_id(&d), name: device_name(&d) }).collect(),
        Err(e) => {
            log::warn!("cpal device enumeration failed: {e}");
            Vec::new()
        }
    }
}

pub fn list_cpal_inputs() -> Vec<DeviceInfo> {
    list(true)
}

pub fn list_cpal_outputs() -> Vec<DeviceInfo> {
    list(false)
}

/// Resolve a device by cpal id string (e.g. `alsa:default`, `wasapi:{...}`)
/// or, failing that, by display name. `None` = host default.
pub fn find_device(id: Option<&str>, output: bool) -> anyhow::Result<Device> {
    let host = cpal::default_host();
    let Some(id) = id else {
        let d = if output { host.default_output_device() } else { host.default_input_device() };
        return d.ok_or_else(|| anyhow!("no default {} device", if output { "output" } else { "input" }));
    };
    if let Ok(did) = cpal::DeviceId::from_str(id) {
        if let Some(d) = host.device_by_id(&did) {
            return Ok(d);
        }
    }
    let devs = if output { host.output_devices() } else { host.input_devices() };
    devs.context("enumerating devices")?
        .find(|d| device_name(d) == id || device_id(d) == id)
        .ok_or_else(|| anyhow!("audio device not found: {id}"))
}

fn pick_input_config(device: &Device, fmt: AudioFormat) -> anyhow::Result<cpal::SupportedStreamConfig> {
    if let Ok(ranges) = device.supported_input_configs() {
        let ranges: Vec<_> = ranges.collect();
        let score = |r: &cpal::SupportedStreamConfigRange| {
            (r.channels() == fmt.channels) as u8 * 2 + (r.sample_format() == SampleFormat::F32) as u8
        };
        if let Some(best) = ranges
            .iter()
            .filter(|r| r.contains_rate(fmt.sample_rate))
            .max_by_key(|r| score(r))
        {
            return Ok(best.with_sample_rate(fmt.sample_rate));
        }
    }
    Ok(device.default_input_config()?)
}

fn pick_output_config(device: &Device, fmt: AudioFormat) -> anyhow::Result<cpal::SupportedStreamConfig> {
    if let Ok(ranges) = device.supported_output_configs() {
        let ranges: Vec<_> = ranges.collect();
        let score = |r: &cpal::SupportedStreamConfigRange| {
            (r.channels() == fmt.channels) as u8 * 2 + (r.sample_format() == SampleFormat::F32) as u8
        };
        if let Some(best) = ranges
            .iter()
            .filter(|r| r.contains_rate(fmt.sample_rate))
            .max_by_key(|r| score(r))
        {
            return Ok(best.with_sample_rate(fmt.sample_rate));
        }
    }
    Ok(device.default_output_config()?)
}

fn build_input<T>(device: &Device, config: StreamConfig, fmt: AudioFormat, mut prod: SampleProd) -> anyhow::Result<cpal::Stream>
where
    T: SizedSample,
    f32: FromSample<T>,
{
    let mut rs = Resampler::new(config.sample_rate, config.channels, fmt);
    let mut conv: Vec<f32> = Vec::new();
    let mut out: Vec<f32> = Vec::new();
    let ch = fmt.channels as usize;
    let name = device_name(device);
    let stream = device.build_input_stream::<T, _, _>(
        config,
        move |data: &[T], _info| {
            conv.clear();
            conv.extend(data.iter().map(|s| f32::from_sample_(*s)));
            out.clear();
            rs.process(&conv, &mut out);
            push_frames(&mut prod, &out, ch);
        },
        move |e| log::warn!("audio input '{name}': {e}"),
        None,
    )?;
    Ok(stream)
}

/// Open a capture stream on `device`. With `loopback` the device is an output
/// device and its default output config is used (WASAPI loopback on Windows).
pub fn cpal_input_source(device: &Device, loopback: bool, fmt: AudioFormat) -> anyhow::Result<Box<dyn AudioSource>> {
    let supported = if loopback { device.default_output_config()? } else { pick_input_config(device, fmt)? };
    let config = supported.config();
    log::info!(
        "capturing '{}' ({} Hz, {} ch, {:?}{})",
        device_name(device),
        config.sample_rate,
        config.channels,
        supported.sample_format(),
        if loopback { ", loopback" } else { "" }
    );
    let (prod, cons) = sample_ring(fmt, RING_SECONDS);
    let stream = match supported.sample_format() {
        SampleFormat::F32 => build_input::<f32>(device, config, fmt, prod)?,
        SampleFormat::F64 => build_input::<f64>(device, config, fmt, prod)?,
        SampleFormat::I8 => build_input::<i8>(device, config, fmt, prod)?,
        SampleFormat::I16 => build_input::<i16>(device, config, fmt, prod)?,
        SampleFormat::I32 => build_input::<i32>(device, config, fmt, prod)?,
        SampleFormat::U8 => build_input::<u8>(device, config, fmt, prod)?,
        SampleFormat::U16 => build_input::<u16>(device, config, fmt, prod)?,
        SampleFormat::U32 => build_input::<u32>(device, config, fmt, prod)?,
        other => bail!("unsupported sample format {other:?}"),
    };
    stream.play()?;
    Ok(Box::new(CpalSource::new(cons, fmt, StreamGuard(stream))))
}

fn build_output<T>(device: &Device, config: StreamConfig, mut cons: SampleCons) -> anyhow::Result<cpal::Stream>
where
    T: SizedSample + FromSample<f32>,
{
    let mut tmp: Vec<f32> = Vec::new();
    let name = device_name(device);
    let stream = device.build_output_stream::<T, _, _>(
        config,
        move |data: &mut [T], _info| {
            tmp.resize(data.len(), 0.0);
            let n = cons.pop_slice(&mut tmp);
            tmp[n..].fill(0.0);
            for (d, s) in data.iter_mut().zip(tmp.iter()) {
                *d = T::from_sample_(*s);
            }
        },
        move |e| log::warn!("monitor output '{name}': {e}"),
        None,
    )?;
    Ok(stream)
}

/// Open a playback stream on `device` fed from a ring. Returns the device
/// format the ring must be filled with, the producer and the stream guard.
pub fn cpal_output(device: &Device, fmt: AudioFormat) -> anyhow::Result<(AudioFormat, SampleProd, StreamGuard)> {
    let supported = pick_output_config(device, fmt)?;
    let config = supported.config();
    let dev_fmt = AudioFormat { sample_rate: config.sample_rate, channels: config.channels };
    let (prod, cons) = sample_ring(dev_fmt, 0.5);
    let stream = match supported.sample_format() {
        SampleFormat::F32 => build_output::<f32>(device, config, cons)?,
        SampleFormat::F64 => build_output::<f64>(device, config, cons)?,
        SampleFormat::I8 => build_output::<i8>(device, config, cons)?,
        SampleFormat::I16 => build_output::<i16>(device, config, cons)?,
        SampleFormat::I32 => build_output::<i32>(device, config, cons)?,
        SampleFormat::U8 => build_output::<u8>(device, config, cons)?,
        SampleFormat::U16 => build_output::<u16>(device, config, cons)?,
        SampleFormat::U32 => build_output::<u32>(device, config, cons)?,
        other => bail!("unsupported sample format {other:?}"),
    };
    stream.play()?;
    log::info!("monitoring to '{}' ({} Hz, {} ch)", device_name(device), dev_fmt.sample_rate, dev_fmt.channels);
    Ok((dev_fmt, prod, StreamGuard(stream)))
}
