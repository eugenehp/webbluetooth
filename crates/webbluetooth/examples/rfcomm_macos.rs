//! Open an RFCOMM channel to a paired Bluetooth Classic device, on macOS.
//!
//! ```sh
//! # List what is paired.
//! cargo run -p webbluetooth --example rfcomm_macos --features rfcomm
//! # Open channel 1 on one of them, by address or by name.
//! cargo run -p webbluetooth --example rfcomm_macos --features rfcomm -- AA:BB:CC:DD:EE:FF 1
//! cargo run -p webbluetooth --example rfcomm_macos --features rfcomm -- "Some Headset" 1
//! # Find the channel of a service over SDP instead, send a message and wait
//! # for it to come back, as the `classic_linux` example's server echoes.
//! cargo run -p webbluetooth --example rfcomm_macos --features rfcomm -- \
//!     AA:BB:CC:DD:EE:FF 6e4a1f3c-2b7d-4c55-9a1e-0f3b5d7c9e21 --ping
//! ```
//!
//! Not part of Web Bluetooth, and not CoreBluetooth either: Bluetooth Classic
//! on a Mac is IOBluetooth, which the `rfcomm` feature links. The device has to
//! be paired in System Settings beforehand.
//!
//! **Events arrive on the main thread's run loop**, so `main` keeps it turning
//! and the work runs on another thread — see `main` below.
//!
//! **Opening needs an entitlement.** macOS refuses an RFCOMM channel with
//! `kIOReturnNotPermitted` unless the binary is signed with
//! `com.apple.security.device.bluetooth`, which a bare `cargo run` binary is
//! not. Listing the paired devices works without it.

#[cfg(not(all(feature = "rfcomm", target_os = "macos")))]
fn main() {
    eprintln!("macOS only, and it needs --features rfcomm.");
    std::process::exit(1);
}

/// IOBluetooth delivers every RFCOMM event — the open completing, each chunk of
/// data, the peer closing — on the main thread's run loop, so `main` hands the
/// work to [`webbluetooth::run_with_main_run_loop`], which runs it on another
/// thread and keeps the main thread's run loop turning until it is done. An app
/// gets this from `NSApplication`; a command-line program has to do it itself.
#[cfg(all(feature = "rfcomm", target_os = "macos"))]
fn main() -> webbluetooth::Result<()> {
    webbluetooth::run_with_main_run_loop(|| futures_executor::block_on(run()))
}

#[cfg(all(feature = "rfcomm", target_os = "macos"))]
async fn run() -> webbluetooth::Result<()> {
    use webbluetooth::stream::StreamExt;
    use webbluetooth::Bluetooth;

    let bluetooth = Bluetooth::shared();
    let paired = bluetooth.paired_devices().await?;

    let mut args: Vec<String> = std::env::args().skip(1).collect();
    let ping = args.iter().any(|arg| arg == "--ping");
    args.retain(|arg| arg != "--ping");
    let mut args = args.into_iter();
    let Some(wanted) = args.next() else {
        println!("{} paired Bluetooth Classic device(s):", paired.len());
        for device in &paired {
            println!(
                "  {}  {}{}",
                device
                    .address
                    .map(|a| a.to_string())
                    .unwrap_or_else(|| "(no address)".into()),
                device.name.as_deref().unwrap_or("(unnamed)"),
                if device.connected {
                    "  [connected]"
                } else {
                    ""
                },
            );
        }
        return Ok(());
    };
    let which = args.next().unwrap_or_else(|| "1".into());

    // A name is resolved to its address here, so the open itself is by
    // address and cannot land on a different device of the same name.
    let address = paired
        .iter()
        .find(|device| device.name.as_deref() == Some(wanted.as_str()))
        .and_then(|device| device.address)
        .map(|a| a.to_string())
        .unwrap_or(wanted);

    // A channel number, or a service UUID to look the channel up by.
    let channel: u8 = match which.parse() {
        Ok(channel) => channel,
        Err(_) => {
            let service = webbluetooth::BluetoothUuid::parse(&which)
                .unwrap_or_else(|_| panic!("neither a channel nor a service UUID: {which}"));
            println!("asking {address} over SDP for {}…", service.as_str());
            let records = bluetooth.query_sdp(&address, service).await?;
            println!("{} matching SDP record(s)", records.len());
            records
                .iter()
                .find_map(|record| record.rfcomm_channel())
                .unwrap_or_else(|| {
                    eprintln!("no record names an RFCOMM channel");
                    std::process::exit(1);
                })
        }
    };

    println!("opening RFCOMM channel {channel} on {address}…");
    let rfcomm = bluetooth.open_rfcomm_channel(&address, channel).await?;
    let mut incoming = rfcomm.take_incoming().expect("first take");
    if ping {
        let message = b"ping from macOS";
        rfcomm.send(message)?;
        let mut echoed = Vec::new();
        while echoed.len() < message.len() {
            let next = incoming.next();
            match webbluetooth::timeout(std::time::Duration::from_secs(10), next).await {
                Ok(Some(bytes)) => echoed.extend_from_slice(&bytes),
                _ => break,
            }
        }
        rfcomm.close();
        if echoed != message {
            eprintln!("echo mismatch: {echoed:?} (closed: {:?})", rfcomm.closed());
            std::process::exit(1);
        }
        println!("echo matched ({} B)", echoed.len());
        return Ok(());
    }
    println!("open. Ctrl-C to stop.");

    while let Some(bytes) = incoming.next().await {
        let hex: Vec<String> = bytes.iter().take(32).map(|b| format!("{b:02x}")).collect();
        println!("{:>4} B  {}", bytes.len(), hex.join(" "));
    }
    println!("closed: {:?}", rfcomm.closed());
    Ok(())
}
