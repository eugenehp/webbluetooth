//! Serve a Bluetooth Classic profile on one Linux machine and dial it from another.
//!
//! ```sh
//! # On the server: register with BlueZ and echo bytes back.
//! cargo run -p webbluetooth --example classic_linux --features rfcomm -- serve
//! # On the client: find the service over SDP, connect, and check the echo.
//! cargo run -p webbluetooth --example classic_linux --features rfcomm -- dial AA:BB:CC:DD:EE:FF
//!
//! # The same over Classic L2CAP, on PSM 0x1001.
//! cargo run -p webbluetooth --example classic_linux --features rfcomm,classic-l2cap -- serve --l2cap
//! cargo run -p webbluetooth --example classic_linux --features rfcomm,classic-l2cap -- dial AA:BB:CC:DD:EE:FF --l2cap
//! ```
//!
//! Not part of Web Bluetooth. The two halves exercise both ends of Classic
//! service discovery: the server publishes an SDP record, and the client has
//! nothing but the peer's address and the service UUID, so it can only connect
//! if the record names the channel or PSM BlueZ really listens on. The RFCOMM
//! server does not choose a channel; one is found for it.
//!
//! The server's adapter has to be connectable, which BlueZ does not make it
//! with nothing paired: `bluetoothctl discoverable on` does it for a while.

#[cfg(not(all(feature = "rfcomm", target_os = "linux", not(feature = "linux-hci"))))]
fn main() {
    eprintln!("Linux (BlueZ) only, and it needs --features rfcomm.");
    std::process::exit(1);
}

/// A private service class, so no system service can answer in its place.
#[cfg(all(feature = "rfcomm", target_os = "linux", not(feature = "linux-hci")))]
const SERVICE: &str = "6e4a1f3c-2b7d-4c55-9a1e-0f3b5d7c9e21";

/// The first PSM in the dynamic range above the reserved ones.
#[cfg(all(
    feature = "classic-l2cap",
    target_os = "linux",
    not(feature = "linux-hci")
))]
const PSM: u16 = 0x1001;

#[cfg(all(feature = "rfcomm", target_os = "linux", not(feature = "linux-hci")))]
fn main() -> webbluetooth::Result<()> {
    futures_executor::block_on(run())
}

#[cfg(all(feature = "rfcomm", target_os = "linux", not(feature = "linux-hci")))]
async fn run() -> webbluetooth::Result<()> {
    use webbluetooth::{Bluetooth, BluetoothUuid};

    let mut args: Vec<String> = std::env::args().skip(1).collect();
    let l2cap = args.iter().any(|arg| arg == "--l2cap");
    args.retain(|arg| arg != "--l2cap");
    if l2cap && cfg!(not(feature = "classic-l2cap")) {
        eprintln!("--l2cap needs --features classic-l2cap.");
        std::process::exit(2);
    }
    let usage = || -> ! {
        eprintln!("usage: classic_linux serve [uuid] [--l2cap] | dial <address> [uuid] [--l2cap]");
        std::process::exit(2);
    };
    let uuid = |arg: Option<&String>| {
        BluetoothUuid::parse(arg.map_or(SERVICE, String::as_str))
            .unwrap_or_else(|_| panic!("not a UUID: {arg:?}"))
    };
    let bluetooth = Bluetooth::shared();
    match args.first().map(String::as_str) {
        Some("serve") => serve(&bluetooth, uuid(args.get(1)), l2cap).await,
        Some("dial") => {
            let Some(address) = args.get(1) else { usage() };
            dial(&bluetooth, address, uuid(args.get(2)), l2cap).await
        }
        _ => usage(),
    }
}

/// Send back everything that arrives until the peer closes. A macro because
/// the RFCOMM and L2CAP channels are different types with the same methods.
#[cfg(all(feature = "rfcomm", target_os = "linux", not(feature = "linux-hci")))]
macro_rules! echo {
    ($channel:expr) => {{
        let channel = $channel;
        let mut incoming = channel.take_incoming().expect("first take");
        while let Some(bytes) = incoming.next().await {
            println!("  echoing {} B", bytes.len());
            channel.send(&bytes)?;
        }
        println!("  closed: {:?}", channel.closed());
    }};
}

/// Send a message and wait for the same bytes to come back.
#[cfg(all(feature = "rfcomm", target_os = "linux", not(feature = "linux-hci")))]
macro_rules! ping {
    ($channel:expr) => {{
        use webbluetooth::stream::StreamExt;

        let channel = $channel;
        let mut incoming = channel.take_incoming().expect("first take");
        let ping = b"ping over bluetooth classic";
        channel.send(ping)?;
        let mut echoed = Vec::new();
        while echoed.len() < ping.len() {
            let next = incoming.next();
            match webbluetooth::timeout(std::time::Duration::from_secs(10), next).await {
                Ok(Some(bytes)) => echoed.extend_from_slice(&bytes),
                Ok(None) => break,
                Err(_) => {
                    eprintln!("no echo within 10 s");
                    std::process::exit(1);
                }
            }
        }
        channel.close();
        if echoed != ping {
            eprintln!("echo mismatch: {echoed:?} (closed: {:?})", channel.closed());
            std::process::exit(1);
        }
        println!("echo matched ({} B)", echoed.len());
        Ok(())
    }};
}

#[cfg(all(feature = "rfcomm", target_os = "linux", not(feature = "linux-hci")))]
async fn serve(
    bluetooth: &webbluetooth::Bluetooth,
    service: webbluetooth::BluetoothUuid,
    l2cap: bool,
) -> webbluetooth::Result<()> {
    use webbluetooth::stream::StreamExt;
    use webbluetooth::{ClassicSecurity, ProfileChannel};

    let mut profile = if l2cap {
        #[cfg(feature = "classic-l2cap")]
        {
            let psm = webbluetooth::ClassicPsm::new(PSM).expect("a valid PSM");
            bluetooth
                .register_classic_l2cap_profile(service, psm, ClassicSecurity::None)
                .await?
        }
        #[cfg(not(feature = "classic-l2cap"))]
        unreachable!("checked in run")
    } else {
        bluetooth
            .register_classic_profile(service, ClassicSecurity::None)
            .await?
    };
    println!("serving {} — Ctrl-C to stop.", service.as_str());
    while let Some(accepted) = profile.next().await {
        match accepted? {
            ProfileChannel::Rfcomm(rfcomm) => {
                println!(
                    "accepted {} on RFCOMM channel {}",
                    rfcomm.peer_id(),
                    rfcomm.psm()
                );
                echo!(&rfcomm);
            }
            #[cfg(feature = "classic-l2cap")]
            ProfileChannel::ClassicL2cap(channel) => {
                println!(
                    "accepted {} on L2CAP PSM 0x{:04x}",
                    channel.peer_id(),
                    channel.psm()
                );
                echo!(&channel);
            }
        }
    }
    Ok(())
}

#[cfg(all(feature = "rfcomm", target_os = "linux", not(feature = "linux-hci")))]
async fn dial(
    bluetooth: &webbluetooth::Bluetooth,
    address: &str,
    service: webbluetooth::BluetoothUuid,
    l2cap: bool,
) -> webbluetooth::Result<()> {
    let records = bluetooth.query_sdp(address, service).await?;
    println!("{} SDP record(s) for {}", records.len(), service.as_str());
    let found = |pick: fn(&webbluetooth::SdpServiceRecord) -> Option<u16>| {
        records.iter().find_map(pick).unwrap_or_else(|| {
            eprintln!("no record names a channel for this transport:");
            for record in &records {
                for (id, value) in record.attributes() {
                    eprintln!("  0x{id:04x}  {value:?}");
                }
            }
            std::process::exit(1);
        })
    };
    if l2cap {
        #[cfg(feature = "classic-l2cap")]
        {
            let psm = found(|record| record.l2cap_psm().filter(|&psm| psm > 0x0003));
            println!("dialling L2CAP PSM 0x{psm:04x} on {address}…");
            let psm = webbluetooth::ClassicPsm::new(psm).expect("a valid PSM");
            let channel = bluetooth.open_classic_l2cap_channel(address, psm).await?;
            return ping!(&channel);
        }
    }
    let channel = found(|record| record.rfcomm_channel().map(u16::from)) as u8;
    println!("dialling RFCOMM channel {channel} on {address}…");
    let rfcomm = bluetooth.open_rfcomm_channel(address, channel).await?;
    ping!(&rfcomm)
}
