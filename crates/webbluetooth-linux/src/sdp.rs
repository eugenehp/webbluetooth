//! Bluetooth Classic SDP queries over the BR/EDR SDP L2CAP PSM.

use crate::sys::{
    close, connect, errno, parse_address, read, socket, SockAddrL2, AF_BLUETOOTH, BTPROTO_L2CAP,
    SOCK_SEQPACKET,
};
use webbluetooth_core::{BluetoothUuid, SdpServiceRecord};

const SDP_PSM: u16 = 0x0001;
const SERVICE_SEARCH_ATTRIBUTE_REQUEST: u8 = 0x06;
const SERVICE_SEARCH_ATTRIBUTE_RESPONSE: u8 = 0x07;
const ERROR_RESPONSE: u8 = 0x01;
/// The most attribute bytes one response may carry. The peer splits anything
/// longer with continuation state, and the read buffer holds a full PDU.
const MAXIMUM_ATTRIBUTE_BYTE_COUNT: u16 = 0xffff;

/// Query SDP service records from a Classic peer by service UUID.
///
/// This is Linux-only and requires a Classic address. The query uses SDP's
/// standard ServiceSearchAttribute transaction and follows continuation state
/// responses until the peer completes the result.
pub fn query(address: &str, service: BluetoothUuid) -> Result<Vec<SdpServiceRecord>, String> {
    let peer =
        parse_address(address).ok_or_else(|| format!("{address:?} is not a Bluetooth address"))?;
    let fd = unsafe { socket(AF_BLUETOOTH, SOCK_SEQPACKET, BTPROTO_L2CAP) };
    if fd < 0 {
        return Err(format!("could not create SDP socket (errno {})", errno()));
    }
    let target = SockAddrL2 {
        family: AF_BLUETOOTH as u16,
        psm: SDP_PSM.to_le(),
        bdaddr: peer,
        cid: 0,
        bdaddr_type: 0,
    };
    if unsafe { connect(fd, &target, std::mem::size_of::<SockAddrL2>() as u32) } < 0 {
        unsafe { close(fd) };
        return Err(format!(
            "could not connect to SDP on {address} (errno {})",
            errno()
        ));
    }
    let result = query_connected(fd, service);
    unsafe { close(fd) };
    result
}

fn query_connected(fd: i32, service: BluetoothUuid) -> Result<Vec<SdpServiceRecord>, String> {
    let mut transaction = 1u16;
    let mut continuation = Vec::new();
    let mut attribute_lists = Vec::new();
    loop {
        let request = request(transaction, service, &continuation);
        let written = unsafe { crate::sys::write(fd, request.as_ptr(), request.len()) };
        if written != request.len() as isize {
            return Err(format!("SDP request failed (errno {})", errno()));
        }
        let mut buffer = vec![0u8; 65535];
        let length = unsafe { read(fd, buffer.as_mut_ptr(), buffer.len()) };
        if length < 0 {
            return Err(format!("SDP response failed (errno {})", errno()));
        }
        let response = &buffer[..length as usize];
        let (payload, next) = response_payload(response, transaction)?;
        // A continued response splits one AttributeLists element at an
        // arbitrary byte, so the pieces are only parseable once joined.
        attribute_lists.extend_from_slice(payload);
        if next.is_empty() {
            return parse_records(&attribute_lists);
        }
        continuation = next;
        transaction = transaction.wrapping_add(1);
    }
}

fn request(transaction: u16, service: BluetoothUuid, continuation: &[u8]) -> Vec<u8> {
    let uuid = uuid_element(service);
    let mut search_pattern = vec![0x35, uuid.len() as u8];
    search_pattern.extend_from_slice(&uuid);
    let attribute_range = [0x35, 0x05, 0x0a, 0x00, 0x00, 0xff, 0xff];
    let mut parameters = search_pattern;
    parameters.extend_from_slice(&MAXIMUM_ATTRIBUTE_BYTE_COUNT.to_be_bytes());
    parameters.extend_from_slice(&attribute_range);
    parameters.push(continuation.len() as u8);
    parameters.extend_from_slice(continuation);
    let mut packet = vec![SERVICE_SEARCH_ATTRIBUTE_REQUEST];
    packet.extend_from_slice(&transaction.to_be_bytes());
    packet.extend_from_slice(&(parameters.len() as u16).to_be_bytes());
    packet.extend_from_slice(&parameters);
    packet
}

fn uuid_element(service: BluetoothUuid) -> Vec<u8> {
    if let Some(value) = service.as_u16() {
        vec![0x19, (value >> 8) as u8, value as u8]
    } else {
        let hex = service.as_str().replace('-', "");
        let mut bytes = Vec::with_capacity(17);
        bytes.push(0x1c);
        for index in (0..32).step_by(2) {
            bytes.push(u8::from_str_radix(&hex[index..index + 2], 16).unwrap_or(0));
        }
        bytes
    }
}

fn response_payload(response: &[u8], transaction: u16) -> Result<(&[u8], Vec<u8>), String> {
    if response.len() < 5 {
        return Err("truncated SDP response".into());
    }
    if response[0] == ERROR_RESPONSE && response.len() >= 7 {
        let code = u16::from_be_bytes([response[5], response[6]]);
        let reason = match code {
            0x0001 => "unsupported SDP version",
            0x0002 => "invalid service record handle",
            0x0003 => "invalid request syntax",
            0x0004 => "invalid PDU size",
            0x0005 => "invalid continuation state",
            0x0006 => "insufficient resources",
            _ => "unknown error",
        };
        return Err(format!(
            "peer refused the SDP query: {reason} (0x{code:04x})"
        ));
    }
    if response[0] != SERVICE_SEARCH_ATTRIBUTE_RESPONSE {
        return Err(format!("unexpected SDP PDU 0x{:02x}", response[0]));
    }
    if u16::from_be_bytes([response[1], response[2]]) != transaction {
        return Err("unexpected SDP transaction ID".into());
    }
    let parameters = u16::from_be_bytes([response[3], response[4]]) as usize;
    if response.len() < 5 + parameters || parameters < 3 {
        return Err("truncated SDP response".into());
    }
    let byte_count = u16::from_be_bytes([response[5], response[6]]) as usize;
    if parameters < 2 + byte_count + 1 || response.len() < 7 + byte_count {
        return Err("invalid SDP attribute byte count".into());
    }
    let continuation_offset = 7 + byte_count;
    let continuation_length = response[continuation_offset] as usize;
    if response.len() < continuation_offset + 1 + continuation_length {
        return Err("truncated SDP continuation state".into());
    }
    Ok((
        &response[7..7 + byte_count],
        response[continuation_offset + 1..continuation_offset + 1 + continuation_length].to_vec(),
    ))
}

/// Parse a complete AttributeLists element: a sequence holding one attribute
/// list sequence per matching record.
fn parse_records(attribute_lists: &[u8]) -> Result<Vec<SdpServiceRecord>, String> {
    let (mut payload, used) = sequence(attribute_lists)?;
    if used != attribute_lists.len() {
        return Err("trailing bytes after SDP attribute lists".into());
    }
    let mut records = Vec::new();
    while !payload.is_empty() {
        let (record, used) = sequence(payload)?;
        records.push(SdpServiceRecord::parse_attribute_list(record).map_err(|e| e.to_string())?);
        payload = &payload[used..];
    }
    Ok(records)
}

/// Split a data element sequence into its body and the bytes it occupies.
///
/// The header byte is the type (6, sequence) in its top five bits and the size
/// descriptor in its low three; descriptors 5, 6 and 7 mean the body length
/// follows in one, two or four bytes.
fn sequence(bytes: &[u8]) -> Result<(&[u8], usize), String> {
    let header = *bytes.first().ok_or("truncated SDP sequence")?;
    if header >> 3 != 6 {
        return Err(format!("expected an SDP sequence, found 0x{header:02x}"));
    }
    let width = match header & 7 {
        5 => 1,
        6 => 2,
        7 => 4,
        _ => {
            return Err(format!(
                "invalid SDP sequence size descriptor 0x{header:02x}"
            ))
        }
    };
    let length = bytes
        .get(1..1 + width)
        .ok_or("truncated SDP sequence header")?
        .iter()
        .fold(0usize, |length, &byte| length << 8 | byte as usize);
    let end = (1 + width)
        .checked_add(length)
        .filter(|&end| end <= bytes.len())
        .ok_or("truncated SDP sequence")?;
    Ok((&bytes[1 + width..end], end))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The AttributeLists a Windows peer sent for SPP (captured by
    /// laris/webbluetooth): one record, service class 0x1101, RFCOMM channel 4.
    const WINDOWS_ATTRIBUTE_LISTS: &[u8] = &[
        0x35, 0x39, 0x35, 0x37, 0x09, 0x00, 0x00, 0x0a, 0x00, 0x01, 0x00, 0x1e, 0x09, 0x00, 0x01,
        0x35, 0x11, 0x1c, 0x00, 0x00, 0x11, 0x01, 0x00, 0x00, 0x10, 0x00, 0x80, 0x00, 0x00, 0x80,
        0x5f, 0x9b, 0x34, 0xfb, 0x09, 0x00, 0x04, 0x35, 0x0c, 0x35, 0x03, 0x19, 0x01, 0x00, 0x35,
        0x05, 0x19, 0x00, 0x03, 0x08, 0x04, 0x09, 0x00, 0x05, 0x35, 0x03, 0x19, 0x10, 0x02,
    ];

    fn response(transaction: u16, payload: &[u8], continuation: &[u8]) -> Vec<u8> {
        let mut parameters = (payload.len() as u16).to_be_bytes().to_vec();
        parameters.extend_from_slice(payload);
        parameters.push(continuation.len() as u8);
        parameters.extend_from_slice(continuation);
        let mut pdu = vec![SERVICE_SEARCH_ATTRIBUTE_RESPONSE];
        pdu.extend_from_slice(&transaction.to_be_bytes());
        pdu.extend_from_slice(&(parameters.len() as u16).to_be_bytes());
        pdu.extend(parameters);
        pdu
    }

    #[test]
    fn request_carries_the_maximum_byte_count_between_pattern_and_attributes() {
        let pdu = request(7, BluetoothUuid::from_u16(0x1101), &[]);
        assert_eq!(
            pdu,
            [
                0x06, 0x00, 0x07, 0x00, 0x0f, // header, 15 parameter bytes
                0x35, 0x03, 0x19, 0x11, 0x01, // search pattern: SPP
                0xff, 0xff, // MaximumAttributeByteCount
                0x35, 0x05, 0x0a, 0x00, 0x00, 0xff, 0xff, // every attribute
                0x00, // no continuation state
            ]
        );
    }

    #[test]
    fn parses_a_windows_attribute_lists_element() {
        let records = parse_records(WINDOWS_ATTRIBUTE_LISTS).expect("parse");
        assert_eq!(records.len(), 1);
        assert_eq!(
            records[0].service_class_uuids(),
            [BluetoothUuid::from_u16(0x1101)]
        );
        assert_eq!(records[0].rfcomm_channel(), Some(4));
    }

    #[test]
    fn joins_continued_fragments_before_parsing() {
        let (first, second) = WINDOWS_ATTRIBUTE_LISTS.split_at(20);
        let mut joined = Vec::new();
        let one = response(1, first, &[0xaa, 0xbb]);
        let (payload, next) = response_payload(&one, 1).expect("first");
        assert_eq!(next, [0xaa, 0xbb]);
        assert!(
            parse_records(payload).is_err(),
            "a fragment alone is not a list"
        );
        joined.extend_from_slice(payload);
        let two = response(2, second, &[]);
        let (payload, next) = response_payload(&two, 2).expect("second");
        assert!(next.is_empty());
        joined.extend_from_slice(payload);
        assert_eq!(parse_records(&joined).expect("parse").len(), 1);
    }

    #[test]
    fn accepts_sixteen_and_thirty_two_bit_sequence_lengths() {
        let record = &WINDOWS_ATTRIBUTE_LISTS[2..];
        for header in [vec![0x36, 0x00, record.len() as u8], {
            let mut h = vec![0x37, 0x00, 0x00, 0x00];
            h.push(record.len() as u8);
            h
        }] {
            let mut lists = header;
            lists.extend_from_slice(record);
            assert_eq!(
                parse_records(&lists).expect("parse")[0].rfcomm_channel(),
                Some(4)
            );
        }
    }

    #[test]
    fn empty_attribute_lists_means_no_records() {
        assert_eq!(parse_records(&[0x35, 0x00]).expect("parse"), []);
    }

    #[test]
    fn rejects_truncated_and_non_sequence_lists() {
        assert!(parse_records(&WINDOWS_ATTRIBUTE_LISTS[..30]).is_err());
        assert!(parse_records(&[0x09, 0x00, 0x01]).is_err());
        assert!(parse_records(&[]).is_err());
    }

    #[test]
    fn reports_the_peers_error_code() {
        let error = [ERROR_RESPONSE, 0x00, 0x01, 0x00, 0x02, 0x00, 0x03];
        let message = response_payload(&error, 1).expect_err("an error PDU");
        assert!(message.contains("invalid request syntax"), "{message}");
    }
}
