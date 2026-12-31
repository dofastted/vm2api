use crate::config::split_host_port;
use crate::error::ProxyError;
use bytes::Bytes;
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt};

/// Marker sent by CRAG preload on OAuth hosts so `kin-proxy` closes before dialing upstream.
/// First byte `b'K'` (0x4b) cannot collide with TLS handshake (0x16).
pub const OAUTH_BLOCK_BANNER: &[u8] = b"KIN-BLOCK\n";

pub fn is_oauth_block_dest(dest: &str) -> bool {
    split_host_port(dest).is_ok_and(|(_, port)| port == 443)
}

pub async fn sniff_oauth_block<R: AsyncRead + Unpin>(
    reader: &mut R,
    dest: &str,
    sniff_timeout: Duration,
) -> Result<Bytes, ProxyError> {
    if !is_oauth_block_dest(dest) || sniff_timeout.is_zero() {
        return Ok(Bytes::new());
    }
    let deadline = tokio::time::Instant::now() + sniff_timeout;
    let mut buf = [0u8; OAUTH_BLOCK_BANNER.len()];

    let first_read = tokio::time::timeout_at(deadline, reader.read(&mut buf[..1])).await;
    let mut n = match first_read {
        Ok(Ok(1)) => 1usize,
        Ok(Ok(_)) | Ok(Err(_)) | Err(_) => return Ok(Bytes::new()),
    };

    if buf[0] != OAUTH_BLOCK_BANNER[0] {
        return Ok(Bytes::copy_from_slice(&buf[..n]));
    }

    while n < OAUTH_BLOCK_BANNER.len() {
        match tokio::time::timeout_at(deadline, reader.read(&mut buf[n..])).await {
            Ok(Ok(0)) | Ok(Err(_)) | Err(_) => {
                return Ok(Bytes::copy_from_slice(&buf[..n]));
            }
            Ok(Ok(m)) => {
                n += m;
                if buf[..n] != OAUTH_BLOCK_BANNER[..n] {
                    return Ok(Bytes::copy_from_slice(&buf[..n]));
                }
            }
        }
    }

    if &buf[..n] == OAUTH_BLOCK_BANNER {
        return Err(ProxyError::OAuthTokenBlocked {
            dest: dest.to_owned(),
        });
    }
    Ok(Bytes::copy_from_slice(&buf[..n]))
}
