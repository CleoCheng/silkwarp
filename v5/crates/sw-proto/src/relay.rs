//! Public-Internet Rendezvous, UDP NAT Hole-Punching & Zero-Knowledge Encrypted Relay Protocol (`SWR5`).
//!
//! Shares the exact same UDP socket with `SW5\0` encrypted media packets so NAT port
//! mappings discovered by `sw-relay` remain 100% valid for direct P2P hole-punching!

use crate::ProtoError;
use sha2::{Digest, Sha256};

pub const RELAY_MAGIC: [u8; 4] = *b"SWR5";
pub const DEFAULT_RELAY_PORT: u16 = 19851;
pub const RELAY_FORWARD_HEADER_LEN: usize = 13; // 4B magic + 1B op + 8B route_token

#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RelayOp {
    HostRegister = 1,
    HostRegisterAck = 2,
    ClientDial = 3,
    DialResponse = 4,
    HostPunchNotify = 5,
    PunchProbe = 6,
    PunchAck = 7,
    RelayForward = 8,
}

impl RelayOp {
    pub fn from_u8(v: u8) -> Result<Self, ProtoError> {
        match v {
            1 => Ok(Self::HostRegister),
            2 => Ok(Self::HostRegisterAck),
            3 => Ok(Self::ClientDial),
            4 => Ok(Self::DialResponse),
            5 => Ok(Self::HostPunchNotify),
            6 => Ok(Self::PunchProbe),
            7 => Ok(Self::PunchAck),
            8 => Ok(Self::RelayForward),
            other => Err(ProtoError::UnknownKind(other)),
        }
    }
}

#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DialStatus {
    Ok = 0,
    HostOffline = 1,
    Unauthorized = 2,
}

impl DialStatus {
    pub fn from_u8(v: u8) -> Self {
        match v {
            0 => Self::Ok,
            1 => Self::HostOffline,
            _ => Self::Unauthorized,
        }
    }
}

/// Deterministic 64-bit keyed hash of a device/host ID.
pub fn hash_host_id(host_id: &str) -> u64 {
    let mut h = Sha256::new();
    h.update(b"silkwarp-v5-host-id:");
    h.update(host_id.trim().as_bytes());
    let digest = h.finalize();
    u64::from_le_bytes(digest[0..8].try_into().unwrap())
}

/// Deterministic 64-bit keyed hash of the shared network/cluster secret.
/// Prevents unauthorized public-internet scanners from abusing `sw-relay`.
pub fn hash_auth_secret(secret: &str) -> u64 {
    let mut h = Sha256::new();
    h.update(b"silkwarp-v5-relay-auth:");
    h.update(secret.trim().as_bytes());
    let digest = h.finalize();
    u64::from_le_bytes(digest[0..8].try_into().unwrap())
}

#[inline]
pub fn is_relay_packet(buf: &[u8]) -> bool {
    buf.len() >= 5 && buf[0..4] == RELAY_MAGIC
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RelayMessage {
    HostRegister {
        host_id_hash: u64,
        auth_hash: u64,
        local_port: u16,
    },
    HostRegisterAck {
        observed_ip: [u8; 4],
        observed_port: u16,
    },
    ClientDial {
        host_id_hash: u64,
        auth_hash: u64,
        client_nonce: u64,
    },
    DialResponse {
        status: DialStatus,
        route_token: u64,
        peer_ip: [u8; 4],
        peer_port: u16,
    },
    HostPunchNotify {
        route_token: u64,
        peer_ip: [u8; 4],
        peer_port: u16,
    },
    PunchProbe {
        route_token: u64,
    },
    PunchAck {
        route_token: u64,
    },
    RelayForward {
        route_token: u64,
        payload: Vec<u8>,
    },
}

impl RelayMessage {
    pub fn encode(&self, out: &mut Vec<u8>) {
        out.extend_from_slice(&RELAY_MAGIC);
        match self {
            Self::HostRegister {
                host_id_hash,
                auth_hash,
                local_port,
            } => {
                out.push(RelayOp::HostRegister as u8);
                out.extend_from_slice(&host_id_hash.to_le_bytes());
                out.extend_from_slice(&auth_hash.to_le_bytes());
                out.extend_from_slice(&local_port.to_le_bytes());
            }
            Self::HostRegisterAck {
                observed_ip,
                observed_port,
            } => {
                out.push(RelayOp::HostRegisterAck as u8);
                out.extend_from_slice(observed_ip);
                out.extend_from_slice(&observed_port.to_le_bytes());
            }
            Self::ClientDial {
                host_id_hash,
                auth_hash,
                client_nonce,
            } => {
                out.push(RelayOp::ClientDial as u8);
                out.extend_from_slice(&host_id_hash.to_le_bytes());
                out.extend_from_slice(&auth_hash.to_le_bytes());
                out.extend_from_slice(&client_nonce.to_le_bytes());
            }
            Self::DialResponse {
                status,
                route_token,
                peer_ip,
                peer_port,
            } => {
                out.push(RelayOp::DialResponse as u8);
                out.push(*status as u8);
                out.extend_from_slice(&route_token.to_le_bytes());
                out.extend_from_slice(peer_ip);
                out.extend_from_slice(&peer_port.to_le_bytes());
            }
            Self::HostPunchNotify {
                route_token,
                peer_ip,
                peer_port,
            } => {
                out.push(RelayOp::HostPunchNotify as u8);
                out.extend_from_slice(&route_token.to_le_bytes());
                out.extend_from_slice(peer_ip);
                out.extend_from_slice(&peer_port.to_le_bytes());
            }
            Self::PunchProbe { route_token } => {
                out.push(RelayOp::PunchProbe as u8);
                out.extend_from_slice(&route_token.to_le_bytes());
            }
            Self::PunchAck { route_token } => {
                out.push(RelayOp::PunchAck as u8);
                out.extend_from_slice(&route_token.to_le_bytes());
            }
            Self::RelayForward {
                route_token,
                payload,
            } => {
                out.push(RelayOp::RelayForward as u8);
                out.extend_from_slice(&route_token.to_le_bytes());
                out.extend_from_slice(payload);
            }
        }
    }

    pub fn decode(buf: &[u8]) -> Result<Self, ProtoError> {
        if buf.len() < 5 {
            return Err(ProtoError::TooShort(buf.len()));
        }
        if buf[0..4] != RELAY_MAGIC {
            return Err(ProtoError::BadMagic);
        }
        let op = RelayOp::from_u8(buf[4])?;
        let b = &buf[5..];
        match op {
            RelayOp::HostRegister => {
                if b.len() < 18 {
                    return Err(ProtoError::TooShort(buf.len()));
                }
                Ok(Self::HostRegister {
                    host_id_hash: u64::from_le_bytes(b[0..8].try_into().unwrap()),
                    auth_hash: u64::from_le_bytes(b[8..16].try_into().unwrap()),
                    local_port: u16::from_le_bytes([b[16], b[17]]),
                })
            }
            RelayOp::HostRegisterAck => {
                if b.len() < 6 {
                    return Err(ProtoError::TooShort(buf.len()));
                }
                Ok(Self::HostRegisterAck {
                    observed_ip: [b[0], b[1], b[2], b[3]],
                    observed_port: u16::from_le_bytes([b[4], b[5]]),
                })
            }
            RelayOp::ClientDial => {
                if b.len() < 24 {
                    return Err(ProtoError::TooShort(buf.len()));
                }
                Ok(Self::ClientDial {
                    host_id_hash: u64::from_le_bytes(b[0..8].try_into().unwrap()),
                    auth_hash: u64::from_le_bytes(b[8..16].try_into().unwrap()),
                    client_nonce: u64::from_le_bytes(b[16..24].try_into().unwrap()),
                })
            }
            RelayOp::DialResponse => {
                if b.len() < 15 {
                    return Err(ProtoError::TooShort(buf.len()));
                }
                Ok(Self::DialResponse {
                    status: DialStatus::from_u8(b[0]),
                    route_token: u64::from_le_bytes(b[1..9].try_into().unwrap()),
                    peer_ip: [b[9], b[10], b[11], b[12]],
                    peer_port: u16::from_le_bytes([b[13], b[14]]),
                })
            }
            RelayOp::HostPunchNotify => {
                if b.len() < 14 {
                    return Err(ProtoError::TooShort(buf.len()));
                }
                Ok(Self::HostPunchNotify {
                    route_token: u64::from_le_bytes(b[0..8].try_into().unwrap()),
                    peer_ip: [b[8], b[9], b[10], b[11]],
                    peer_port: u16::from_le_bytes([b[12], b[13]]),
                })
            }
            RelayOp::PunchProbe => {
                if b.len() < 8 {
                    return Err(ProtoError::TooShort(buf.len()));
                }
                Ok(Self::PunchProbe {
                    route_token: u64::from_le_bytes(b[0..8].try_into().unwrap()),
                })
            }
            RelayOp::PunchAck => {
                if b.len() < 8 {
                    return Err(ProtoError::TooShort(buf.len()));
                }
                Ok(Self::PunchAck {
                    route_token: u64::from_le_bytes(b[0..8].try_into().unwrap()),
                })
            }
            RelayOp::RelayForward => {
                if b.len() < 8 {
                    return Err(ProtoError::TooShort(buf.len()));
                }
                Ok(Self::RelayForward {
                    route_token: u64::from_le_bytes(b[0..8].try_into().unwrap()),
                    payload: b[8..].to_vec(),
                })
            }
        }
    }
}

/// Fast zero-copy parser for the `RelayForward` hot path.
#[inline]
pub fn parse_relay_forward(buf: &[u8]) -> Option<(u64, &[u8])> {
    if buf.len() >= RELAY_FORWARD_HEADER_LEN
        && buf[0..4] == RELAY_MAGIC
        && buf[4] == RelayOp::RelayForward as u8
    {
        let token = u64::from_le_bytes(buf[5..13].try_into().unwrap());
        Some((token, &buf[13..]))
    } else {
        None
    }
}

/// Fast header writer for wrapping an encrypted `SW5` packet into `RelayForward`.
#[inline]
pub fn wrap_relay_forward(route_token: u64, sw5_payload: &[u8], out: &mut Vec<u8>) {
    out.clear();
    out.reserve(RELAY_FORWARD_HEADER_LEN + sw5_payload.len());
    out.extend_from_slice(&RELAY_MAGIC);
    out.push(RelayOp::RelayForward as u8);
    out.extend_from_slice(&route_token.to_le_bytes());
    out.extend_from_slice(sw5_payload);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn relay_messages_round_trip() {
        let msgs = vec![
            RelayMessage::HostRegister {
                host_id_hash: hash_host_id("dev-workstation-01"),
                auth_hash: hash_auth_secret("cluster-secret"),
                local_port: 19850,
            },
            RelayMessage::HostRegisterAck {
                observed_ip: [203, 0, 113, 15],
                observed_port: 44123,
            },
            RelayMessage::ClientDial {
                host_id_hash: hash_host_id("dev-workstation-01"),
                auth_hash: hash_auth_secret("cluster-secret"),
                client_nonce: 0xAABB_CCDD,
            },
            RelayMessage::DialResponse {
                status: DialStatus::Ok,
                route_token: 42,
                peer_ip: [203, 0, 113, 15],
                peer_port: 44123,
            },
            RelayMessage::HostPunchNotify {
                route_token: 42,
                peer_ip: [198, 51, 100, 8],
                peer_port: 51234,
            },
            RelayMessage::PunchProbe { route_token: 42 },
            RelayMessage::PunchAck { route_token: 42 },
            RelayMessage::RelayForward {
                route_token: 42,
                payload: vec![1, 2, 3, 4, 5],
            },
        ];

        for msg in msgs {
            let mut buf = Vec::new();
            msg.encode(&mut buf);
            assert!(is_relay_packet(&buf));
            assert_eq!(RelayMessage::decode(&buf).unwrap(), msg);
        }

        let mut fwd = Vec::new();
        wrap_relay_forward(99, b"SW5\0encrypted", &mut fwd);
        let (tok, payload) = parse_relay_forward(&fwd).unwrap();
        assert_eq!(tok, 99);
        assert_eq!(payload, b"SW5\0encrypted");
    }
}
