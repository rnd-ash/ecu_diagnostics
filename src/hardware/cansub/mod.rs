//! Diagnostic implementation for the CSS Electronics CANsub.2 / CANsub.4
//!
//! The CANsub connects over USB or Ethernet as a network device. A channel is
//! configured through the device REST API and frames are exchanged over the
//! channel WebSocket, both over TLS verified against the CANsub root
//! certificate (connecting by IP address verifies the chain, not the hostname).
//! No vendor driver or library is needed, so this works on any platform.
//!
//! ```no_run
//! use ecu_diagnostics::hardware::{Hardware, cansub::CansubDevice};
//!
//! // Device hostname (<id>-usb.local / <id>-eth.local) or IP address, channel 1 = CAN1
//! let mut dev = CansubDevice::new("192.168.1.10", 1).unwrap();
//! let mut can = dev.create_can_channel().unwrap();
//! can.set_can_cfg(500_000, false).unwrap();
//! can.open().unwrap();
//! ```

mod api;
mod protocol;

use std::{
    collections::VecDeque,
    fmt::Debug,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use serde_json::{Value, json};
use tungstenite::{
    Message,
    protocol::{CloseFrame, frame::coding::CloseCode},
};

use self::api::api_error;
use super::{Hardware, HardwareCapabilities, HardwareError, HardwareInfo, HardwareResult};
use crate::{
    channel::{CanChannel, CanFrame, ChannelError, ChannelResult, IsoTPChannel, PacketChannel},
    hardware::sw_isotp::SoftwareIsoTpChannel,
};

const API_VERSION: &str = "05.00";
/// Wait between polls that found no data. The channel socket is non-blocking:
/// a timed-out blocking read can lose data on Windows.
const IDLE_WAIT: Duration = Duration::from_millis(1);
/// Time allowed for queued frames to be sent when closing, before the device
/// is asked to discard them.
const CLOSE_TIMEOUT: Duration = Duration::from_secs(3);
/// Frames kept when nobody reads them.
const RX_QUEUE_LIMIT: usize = 100_000;

/// Data phase timing of the device (1 Mbit/s). It is required by the
/// device but never used by classic CAN frames.
const DATA_TIMING: (u32, u32, u32, u32) = (4, 15, 4, 4);

/// Bit timing for the 80 MHz CAN clock: the lowest prescaler giving 8-80 time
/// quanta per bit within 0.5% of `baud`, with an 80% sample point.
fn nominal_timing(baud: u32) -> Option<(u32, u32, u32, u32)> {
    const CLOCK: f64 = 80_000_000.0;
    let baud = baud as f64;
    for brp in 1..=512u32 {
        let tq = (CLOCK / (baud * brp as f64)).round();
        if tq < 8.0 {
            break;
        }
        if tq > 80.0 || (CLOCK / (tq * brp as f64) - baud).abs() > baud * 0.005 {
            continue;
        }
        let seg1 = (tq * 0.8).round() as u32 - 1;
        let seg2 = tq as u32 - 1 - seg1;
        return Some((brp, seg1, seg2, seg2.min(4)));
    }
    None
}

fn timing_json((brp, seg1, seg2, sjw): (u32, u32, u32, u32)) -> Value {
    json!({"brp": brp, "seg1": seg1, "seg2": seg2, "sjw": sjw})
}

fn would_block(error: &tungstenite::Error) -> bool {
    matches!(error, tungstenite::Error::Io(e) if e.kind() == std::io::ErrorKind::WouldBlock)
}

fn ws_error(error: tungstenite::Error) -> ChannelError {
    match error {
        tungstenite::Error::Io(e) => ChannelError::IOError(Arc::new(e)),
        e => ChannelError::HardwareError(api_error(0, format!("WebSocket error: {e}"))),
    }
}

/// CANsub channel
#[derive(Debug)]
pub struct CansubDevice {
    info: HardwareInfo,
    can_channel: Option<CansubCanChannel>,
    device: Arc<api::Device>,
    channel: u8,
}

impl CansubDevice {
    /// Connects to a CANsub and checks the API version. `address` is the device
    /// hostname (`<id>-usb.local` or `<id>-eth.local`) or IPv4 address, optionally
    /// followed by `:port`. `channel` is the device channel, starting at 1 for CAN1.
    pub fn new(address: &str, channel: u8) -> HardwareResult<Self> {
        let device = api::Device::new(address)?;
        let version = device.request("GET", "/version", None)?;
        let version = version.as_ref().and_then(Value::as_str).unwrap_or_default();
        if version != API_VERSION {
            return Err(api_error(0, format!("unsupported API version {version:?}")));
        }
        // Only used for the firmware version.
        let info = device
            .request("GET", "/info", None)
            .ok()
            .flatten()
            .unwrap_or_default();
        Ok(Self {
            info: HardwareInfo {
                name: format!("CANsub {address}@{channel}"),
                vendor: Some("CSS Electronics".into()),
                device_fw_version: info["fw_ver"].as_str().map(String::from),
                api_version: Some(version.into()),
                library_version: None,
                library_location: None,
                capabilities: HardwareCapabilities {
                    iso_tp: false,
                    can: true,
                    kline: false,
                    kline_kwp: false,
                    sae_j1850: false,
                    sci: false,
                    ip: false,
                },
            },
            can_channel: None,
            device: Arc::new(device),
            channel,
        })
    }
}

impl Hardware for CansubDevice {
    fn create_iso_tp_channel(&mut self) -> HardwareResult<Box<dyn IsoTPChannel>> {
        if self.can_channel.is_none() {
            let can = self.create_can_channel()?;
            Ok(Box::new(SoftwareIsoTpChannel::new(can, 100_000)))
        } else {
            Err(HardwareError::ConflictingChannel)
        }
    }

    fn create_can_channel(&mut self) -> HardwareResult<Box<dyn CanChannel>> {
        let channel = self.can_channel.get_or_insert_with(|| CansubCanChannel {
            device: self.device.clone(),
            channel: self.channel,
            baud: None,
            connection: Arc::new(Mutex::new(None)),
        });
        Ok(Box::new(channel.clone()))
    }

    fn is_iso_tp_channel_open(&self) -> bool {
        false
    }

    fn is_can_channel_open(&self) -> bool {
        self.can_channel.is_some()
    }

    fn read_battery_voltage(&mut self) -> Option<f32> {
        None
    }

    fn read_ignition_voltage(&mut self) -> Option<f32> {
        None
    }

    fn get_info(&self) -> &HardwareInfo {
        &self.info
    }

    fn is_connected(&self) -> bool {
        true
    }
}

/// An open channel WebSocket. Dropping it closes the channel.
struct Connection {
    device: Arc<api::Device>,
    channel: u8,
    websocket: api::WebSocket,
    decoder: protocol::Decoder,
    rx: VecDeque<CanFrame>,
}

impl Connection {
    fn open(device: Arc<api::Device>, channel: u8, baud: u32) -> HardwareResult<Self> {
        let timing = nominal_timing(baud)
            .ok_or_else(|| api_error(0, format!("unsupported baud rate {baud}")))?;
        let ch = format!("/can/{channel}");

        let status = device.request("GET", &ch, None)?.unwrap_or_default();
        let state = status["state"].as_str().unwrap_or_default();
        if state != "stopped" {
            return Err(api_error(
                0,
                format!("channel {channel} cannot be opened (state: {state})"),
            ));
        }

        // Replace filters and periodic transmissions left by a previous client.
        for kind in ["filter", "transmit"] {
            let path = format!("{ch}/{kind}");
            let ids = device.request("GET", &path, None)?.unwrap_or_default();
            for id in ids
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_u64)
            {
                device.request("DELETE", &format!("{path}/{id}"), None)?;
            }
        }
        for extended in [false, true] {
            let filter = json!({"is_extended": extended, "is_range": false, "f1": 0, "f2": 0});
            device.request("POST", &format!("{ch}/filter"), Some(&filter))?;
        }
        let phy = json!({
            "listen_only": false,
            "auto_reset": true,
            "error_frames": false,
            "tx_ack_frames": false,
            "timing": timing_json(timing),
            "timing_data": timing_json(DATA_TIMING),
        });
        device.request("PUT", &format!("{ch}/phy"), Some(&phy))?;

        let websocket = device.websocket(channel)?;
        websocket
            .get_ref()
            .sock
            .set_nonblocking(true)
            .map_err(|e| api_error(0, e))?;
        Ok(Self {
            device,
            channel,
            websocket,
            decoder: protocol::Decoder::default(),
            rx: VecDeque::new(),
        })
    }

    /// Reads the frames that have arrived, without waiting.
    fn poll(&mut self) -> ChannelResult<()> {
        // Continue a write that would have blocked.
        match self.websocket.flush() {
            Err(e) if !would_block(&e) => return Err(ws_error(e)),
            _ => {}
        }
        loop {
            match self.websocket.read() {
                Ok(Message::Binary(data)) => self.decoder.decode(&data, &mut self.rx),
                Ok(Message::Close(_)) => {
                    return Err(api_error(0, "channel closed by the device").into());
                }
                Ok(_) => {}
                Err(e) if would_block(&e) => break,
                Err(e) => return Err(ws_error(e)),
            }
        }
        while self.rx.len() > RX_QUEUE_LIMIT {
            self.rx.pop_front();
        }
        Ok(())
    }

    fn write(&mut self, frames: &[CanFrame]) -> ChannelResult<()> {
        for batch in frames.chunks(protocol::MAX_BATCH_SIZE / 19) {
            let mut payload = Vec::new();
            for frame in batch {
                protocol::encode_frame(frame, &mut payload);
            }
            let message = Message::Binary(protocol::hdlc_encode(&payload).into());
            match self.websocket.send(message) {
                // A write that would block is buffered and flushed by the next poll.
                Err(e) if !would_block(&e) => return Err(ws_error(e)),
                _ => {}
            }
        }
        Ok(())
    }
}

impl Drop for Connection {
    /// Sends a WebSocket close, which makes the device transmit its queued
    /// frames and close the channel. The device is asked to discard the frames
    /// if this takes longer than [`CLOSE_TIMEOUT`].
    fn drop(&mut self) {
        let _ = self.websocket.close(Some(CloseFrame {
            code: CloseCode::Normal,
            reason: Default::default(),
        }));
        let mut deadline = Instant::now() + CLOSE_TIMEOUT;
        let mut discarded = false;
        loop {
            match self.websocket.read() {
                Ok(_) => {}
                Err(e) if would_block(&e) => std::thread::sleep(IDLE_WAIT),
                Err(_) => return,
            }
            if Instant::now() > deadline {
                if discarded {
                    log::warn!("CANsub channel {} did not confirm the close", self.channel);
                    return;
                }
                let path = format!("/can/{}/ws", self.channel);
                let _ = self.device.request("DELETE", &path, None);
                discarded = true;
                deadline = Instant::now() + CLOSE_TIMEOUT;
            }
        }
    }
}

/// CANsub CAN channel
#[derive(Clone)]
pub struct CansubCanChannel {
    device: Arc<api::Device>,
    channel: u8,
    baud: Option<u32>,
    connection: Arc<Mutex<Option<Connection>>>,
}

impl Debug for CansubCanChannel {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CansubCanChannel")
            .field("channel", &self.channel)
            .field("baud", &self.baud)
            .finish()
    }
}

impl CansubCanChannel {
    fn with_connection<T>(
        &self,
        f: impl FnOnce(&mut Connection) -> ChannelResult<T>,
    ) -> ChannelResult<T> {
        match self.connection.lock()?.as_mut() {
            Some(connection) => f(connection),
            None => Err(ChannelError::InterfaceNotOpen),
        }
    }
}

impl CanChannel for CansubCanChannel {
    fn set_can_cfg(&mut self, baud: u32, _use_extended: bool) -> ChannelResult<()> {
        nominal_timing(baud).ok_or(ChannelError::ConfigurationError)?;
        self.baud = Some(baud);
        Ok(())
    }
}

impl PacketChannel<CanFrame> for CansubCanChannel {
    fn open(&mut self) -> ChannelResult<()> {
        let mut connection = self.connection.lock()?;
        if connection.is_none() {
            let baud = self.baud.ok_or(ChannelError::ConfigurationError)?;
            *connection = Some(Connection::open(self.device.clone(), self.channel, baud)?);
        }
        Ok(())
    }

    fn is_open(&self) -> bool {
        self.connection.lock().map(|c| c.is_some()).unwrap_or(false)
    }

    fn close(&mut self) -> ChannelResult<()> {
        let connection = self.connection.lock()?.take();
        drop(connection);
        Ok(())
    }

    fn write_packets(&mut self, packets: Vec<CanFrame>, _timeout_ms: u32) -> ChannelResult<()> {
        self.with_connection(|connection| connection.write(&packets))
    }

    fn read_packets(&mut self, max: usize, timeout_ms: u32) -> ChannelResult<Vec<CanFrame>> {
        let start = Instant::now();
        loop {
            let frames = self.with_connection(|connection| {
                connection.poll()?;
                let n = connection.rx.len().min(max);
                Ok(connection.rx.drain(..n).collect::<Vec<_>>())
            })?;
            if !frames.is_empty() {
                return Ok(frames);
            }
            // Lets other threads use the channel while waiting.
            std::thread::sleep(IDLE_WAIT);
            if start.elapsed().as_millis() >= timeout_ms as u128 {
                return Err(ChannelError::BufferEmpty);
            }
        }
    }

    fn clear_rx_buffer(&mut self) -> ChannelResult<()> {
        self.with_connection(|connection| {
            connection.poll()?;
            connection.rx.clear();
            Ok(())
        })
    }

    fn clear_tx_buffer(&mut self) -> ChannelResult<()> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::nominal_timing;

    #[test]
    fn bit_timing() {
        assert_eq!(nominal_timing(500_000), Some((2, 63, 16, 4)));
        assert_eq!(nominal_timing(83_333), Some((12, 63, 16, 4)));
        assert_eq!(nominal_timing(1_000_000), Some((1, 63, 16, 4)));
        assert_eq!(nominal_timing(3_000_000), None);
    }
}
