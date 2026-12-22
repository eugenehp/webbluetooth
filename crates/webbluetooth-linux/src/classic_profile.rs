//! BlueZ Classic `Profile1` registration and RFCOMM connection delivery.

use crate::bluez::{interfaces, Bluez};
use crate::dbus::Connection;
use crate::dbus::{Message, Value};
#[cfg(feature = "classic-l2cap")]
use crate::l2cap_classic::{Channel as ClassicL2capChannelImpl, ClassicL2capChannel};
#[cfg(feature = "rfcomm")]
use crate::rfcomm::{Channel, RfcommChannel};
use futures_channel::mpsc;
use futures_core::Stream;
use std::pin::Pin;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use webbluetooth_core::{BluetoothUuid, ClassicSecurity, Error, Result};

static NEXT_PROFILE: AtomicUsize = AtomicUsize::new(0);

/// A channel accepted by a registered BlueZ Classic profile.
pub enum ProfileChannel {
    /// RFCOMM profile connection.
    #[cfg(feature = "rfcomm")]
    Rfcomm(RfcommChannel),
    /// Classic L2CAP profile connection.
    #[cfg(feature = "classic-l2cap")]
    ClassicL2cap(ClassicL2capChannel),
}

/// A Classic profile registered with BlueZ.
pub struct ProfileRegistration {
    connection: Arc<Connection>,
    path: String,
    incoming: mpsc::UnboundedReceiver<Result<ProfileChannel>>,
}

impl Stream for ProfileRegistration {
    type Item = Result<ProfileChannel>;

    fn poll_next(
        mut self: Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<Self::Item>> {
        Pin::new(&mut self.incoming).poll_next(cx)
    }
}

impl ProfileRegistration {
    /// Register an RFCOMM profile with BlueZ, on a free server channel.
    #[cfg(feature = "rfcomm")]
    pub fn register(
        bluez: &Bluez,
        service: BluetoothUuid,
        security: ClassicSecurity,
    ) -> Result<Self> {
        Self::register_rfcomm(bluez, service, security)
    }

    /// Register an RFCOMM profile with BlueZ, on a free server channel.
    ///
    /// The channel is chosen here rather than left to BlueZ, which given no
    /// channel for a UUID it does not know opens no RFCOMM listener at all and
    /// publishes a record naming none.
    #[cfg(feature = "rfcomm")]
    pub fn register_rfcomm(
        bluez: &Bluez,
        service: BluetoothUuid,
        security: ClassicSecurity,
    ) -> Result<Self> {
        let channel = crate::rfcomm::free_channel().map_err(Error::Network)?;
        Self::register_transport(bluez, service, security, Transport::RfcommChannel(channel))
    }

    /// Register RFCOMM on a specific server channel.
    #[cfg(feature = "rfcomm")]
    pub fn register_rfcomm_channel(
        bluez: &Bluez,
        service: BluetoothUuid,
        channel: u8,
        security: ClassicSecurity,
    ) -> Result<Self> {
        if !(1..=30).contains(&channel) {
            return Err(Error::InvalidModification(
                "RFCOMM channel must be between 1 and 30".into(),
            ));
        }
        Self::register_transport(bluez, service, security, Transport::RfcommChannel(channel))
    }

    /// Register a Classic L2CAP profile with BlueZ.
    #[cfg(feature = "classic-l2cap")]
    pub fn register_l2cap(
        bluez: &Bluez,
        service: BluetoothUuid,
        psm: webbluetooth_core::ClassicPsm,
        security: ClassicSecurity,
    ) -> Result<Self> {
        Self::register_transport(bluez, service, security, Transport::ClassicL2cap(psm))
    }

    fn register_transport(
        bluez: &Bluez,
        service: BluetoothUuid,
        security: ClassicSecurity,
        transport: Transport,
    ) -> Result<Self> {
        let path = format!(
            "/org/webbluetooth/profile{}",
            NEXT_PROFILE.fetch_add(1, Ordering::Relaxed)
        );
        let (tx, rx) = mpsc::unbounded();
        let handler = Arc::new(ProfileHandler {
            tx,
            security,
            transport,
        });
        bluez.export(&path, handler);
        let mut options = vec![
            ("Name".into(), Value::Str("webbluetooth".into())),
            ("Role".into(), Value::Str("server".into())),
            (
                "RequireAuthentication".into(),
                Value::Bool(matches!(
                    security,
                    ClassicSecurity::Authentication
                        | ClassicSecurity::Encryption
                        | ClassicSecurity::SecureEncryption
                )),
            ),
            ("RequireAuthorization".into(), Value::Bool(false)),
        ];
        // BlueZ listens on the channel or PSM named here and publishes the SDP
        // record for it. Its `ServiceRecord` option takes the record as XML
        // text, not SDP bytes, so the record is left to BlueZ.
        options.push(match transport {
            #[cfg(feature = "rfcomm")]
            Transport::RfcommChannel(channel) => ("Channel".into(), Value::Uint16(channel.into())),
            #[cfg(feature = "classic-l2cap")]
            Transport::ClassicL2cap(psm) => ("PSM".into(), Value::Uint16(psm.get())),
        });
        let options = Value::dict(options);
        bluez
            .call(
                "/org/bluez",
                interfaces::PROFILE_MANAGER,
                "RegisterProfile",
                vec![
                    Value::ObjectPath(path.clone()),
                    Value::Str(service.as_str().into()),
                    options,
                ],
            )
            .map_err(|error| Error::Network(format!("RegisterProfile failed: {error}")))?;
        Ok(Self {
            connection: bluez.connection().clone(),
            path,
            incoming: rx,
        })
    }
}

impl ProfileRegistration {
    /// Unregister this profile from BlueZ.
    pub fn unregister(&mut self) -> Result<()> {
        self.connection
            .call_blocking(
                Message::call(
                    "org.bluez",
                    "/org/bluez",
                    interfaces::PROFILE_MANAGER,
                    "UnregisterProfile",
                )
                .with_body(vec![Value::ObjectPath(self.path.clone())]),
                std::time::Duration::from_secs(30),
            )
            .map_err(|error| Error::Network(format!("UnregisterProfile failed: {error}")))?;
        Ok(())
    }
}

impl Drop for ProfileRegistration {
    fn drop(&mut self) {
        let _ = self.unregister();
    }
}

struct ProfileHandler {
    tx: mpsc::UnboundedSender<Result<ProfileChannel>>,
    security: ClassicSecurity,
    transport: Transport,
}

#[derive(Clone, Copy)]
enum Transport {
    #[cfg(feature = "rfcomm")]
    RfcommChannel(u8),
    #[cfg(feature = "classic-l2cap")]
    ClassicL2cap(webbluetooth_core::ClassicPsm),
}

impl crate::dbus::connection::ObjectHandler for ProfileHandler {
    fn handle(&self, call: &Message) -> std::result::Result<Vec<Value>, (String, String)> {
        if call.interface.as_deref() != Some(interfaces::PROFILE) {
            return Err((
                "org.freedesktop.DBus.Error.UnknownMethod".into(),
                "not Profile1".into(),
            ));
        }
        match call.member.as_deref() {
            Some("Release") => Ok(Vec::new()),
            Some("RequestDisconnection") => Ok(Vec::new()),
            Some("NewConnection") => self.new_connection(call),
            _ => Err((
                "org.freedesktop.DBus.Error.UnknownMethod".into(),
                "unknown Profile1 method".into(),
            )),
        }
    }
}

impl ProfileHandler {
    fn new_connection(&self, call: &Message) -> std::result::Result<Vec<Value>, (String, String)> {
        let fd_index = call.body.get(1).and_then(Value::as_u64).ok_or_else(|| {
            (
                "org.bluez.Error.Rejected".into(),
                "NewConnection did not carry an FD".into(),
            )
        })? as usize;
        let original_fd = *call.received_fds.get(fd_index).ok_or_else(|| {
            (
                "org.bluez.Error.Rejected".into(),
                "NewConnection FD index was invalid".into(),
            )
        })?;
        let fd = crate::dbus::fds::duplicate(original_fd).map_err(|error| {
            (
                "org.bluez.Error.Rejected".into(),
                format!("could not duplicate NewConnection FD: {error}"),
            )
        })?;
        if let Err(errno) = crate::sys::set_blocking(fd) {
            unsafe { crate::sys::close(fd) };
            return Err((
                "org.bluez.Error.Rejected".into(),
                format!("could not make the NewConnection FD blocking (errno {errno})"),
            ));
        }
        // The device's object path ends in `dev_AA_BB_CC_DD_EE_FF`.
        let peer = call
            .body
            .first()
            .and_then(Value::as_str)
            .and_then(|path| path.rsplit('/').next())
            .and_then(|name| name.strip_prefix("dev_"))
            .map(|address| address.replace('_', ":"))
            .unwrap_or_default();
        let (sink, wrapper, incoming) = webbluetooth_core::l2cap::sink();
        let _ = self.security;
        let result = match self.transport {
            #[cfg(feature = "rfcomm")]
            Transport::RfcommChannel(number) => {
                let channel = Channel::adopt_fd(fd, number, peer, sink);
                Ok(ProfileChannel::Rfcomm(RfcommChannel::new(
                    channel, wrapper, incoming,
                )))
            }
            #[cfg(feature = "classic-l2cap")]
            Transport::ClassicL2cap(psm) => {
                let channel = ClassicL2capChannelImpl::adopt_fd(fd, psm, peer, sink);
                Ok(ProfileChannel::ClassicL2cap(ClassicL2capChannel::new(
                    channel, wrapper, incoming,
                )))
            }
        };
        self.tx.unbounded_send(result).map_err(|_| {
            (
                "org.bluez.Error.Rejected".into(),
                "profile listener is closed".into(),
            )
        })?;
        Ok(Vec::new())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_registration_path_is_unique() {
        assert_ne!(
            format!(
                "/org/webbluetooth/profile{}",
                NEXT_PROFILE.fetch_add(1, Ordering::Relaxed)
            ),
            format!(
                "/org/webbluetooth/profile{}",
                NEXT_PROFILE.fetch_add(1, Ordering::Relaxed)
            )
        );
    }
}
