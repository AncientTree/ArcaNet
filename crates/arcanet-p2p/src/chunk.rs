//! Chunk transfer protocol: `/arcanet/chunk/0.1.0`.
//!
//! Uses a custom CBOR codec because libp2p's built-in `request_response::cbor`
//! codec caps requests at 1 MiB, which is too small for 2 MiB shards.

use std::{io, marker::PhantomData, time::Duration};

use arcanet_core::ChunkRequest;
use async_trait::async_trait;
use futures::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use libp2p::{
    request_response::{self, ProtocolSupport},
    StreamProtocol,
};
use serde::{de::DeserializeOwned, Deserialize, Serialize};

pub const CHUNK_PROTOCOL: &str = "/arcanet/chunk/0.1.0";
/// Maximum encoded CBOR frame accepted on either direction.
pub const MAX_FRAME_BYTES: u64 = 16 * 1024 * 1024;
/// Request timeout for chunk transfers (2 MiB shards over slow/relayed links).
pub const CHUNK_REQUEST_TIMEOUT: Duration = Duration::from_secs(120);

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ChunkProtocolRequest {
    /// Fetch a chunk. The request packet carries the mandatory payment voucher.
    Get(ChunkRequest),
    /// Store a chunk on the remote peer (push distribution).
    Put {
        chunk_id: String,
        #[serde(with = "serde_bytes")]
        data: Vec<u8>,
        #[serde(with = "serde_bytes")]
        voucher: Vec<u8>,
    },
    /// Fetch the encrypted manifest blob for a hash alias lookup key.
    GetManifest {
        /// 64-char lowercase hex of the derived lookup key.
        lookup_key: String,
        #[serde(with = "serde_bytes")]
        voucher: Vec<u8>,
    },
    /// Replicate an encrypted manifest blob to a remote peer.
    PutManifest {
        lookup_key: String,
        #[serde(with = "serde_bytes")]
        blob: Vec<u8>,
        #[serde(with = "serde_bytes")]
        voucher: Vec<u8>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ChunkProtocolResponse {
    Chunk {
        chunk_id: String,
        #[serde(with = "serde_bytes")]
        data: Vec<u8>,
    },
    Stored {
        chunk_id: String,
    },
    NotFound {
        chunk_id: String,
    },
    ManifestBlob {
        lookup_key: String,
        #[serde(with = "serde_bytes")]
        blob: Vec<u8>,
    },
    ManifestStored {
        lookup_key: String,
    },
    ManifestNotFound {
        lookup_key: String,
    },
    Error {
        message: String,
    },
}

/// Custom CBOR codec with a frame size limit large enough for 2 MiB shards.
#[derive(Debug, Clone)]
pub struct ChunkCodec {
    max_frame_bytes: u64,
    _phantom: PhantomData<(ChunkProtocolRequest, ChunkProtocolResponse)>,
}

impl Default for ChunkCodec {
    fn default() -> Self {
        Self::new()
    }
}

impl ChunkCodec {
    pub fn new() -> Self {
        Self {
            max_frame_bytes: MAX_FRAME_BYTES,
            _phantom: PhantomData,
        }
    }

    #[cfg(test)]
    fn with_max_frame_bytes(max_frame_bytes: u64) -> Self {
        Self {
            max_frame_bytes,
            _phantom: PhantomData,
        }
    }
}

fn decode_io_error(err: cbor4ii::serde::DecodeError<std::convert::Infallible>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, err.to_string())
}

fn encode_io_error(
    err: cbor4ii::serde::EncodeError<std::collections::TryReserveError>,
) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, err.to_string())
}

async fn read_frame<T, D>(io: &mut T, max_frame_bytes: u64) -> io::Result<D>
where
    T: AsyncRead + Unpin + Send,
    D: DeserializeOwned,
{
    let mut buf = Vec::new();
    let mut limited = io.take(max_frame_bytes + 1);
    limited.read_to_end(&mut buf).await?;
    if buf.len() as u64 > max_frame_bytes {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "CBOR frame exceeds maximum allowed size",
        ));
    }
    cbor4ii::serde::from_slice(&buf).map_err(decode_io_error)
}

async fn write_frame<T, S>(io: &mut T, frame: &S, max_frame_bytes: u64) -> io::Result<()>
where
    T: AsyncWrite + Unpin + Send,
    S: Serialize,
{
    let data: Vec<u8> = cbor4ii::serde::to_vec(Vec::new(), frame).map_err(encode_io_error)?;
    if data.len() as u64 > max_frame_bytes {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "CBOR frame exceeds maximum allowed size",
        ));
    }
    io.write_all(&data).await?;
    Ok(())
}

#[async_trait]
impl request_response::Codec for ChunkCodec {
    type Protocol = StreamProtocol;
    type Request = ChunkProtocolRequest;
    type Response = ChunkProtocolResponse;

    async fn read_request<T>(&mut self, _: &Self::Protocol, io: &mut T) -> io::Result<Self::Request>
    where
        T: AsyncRead + Unpin + Send,
    {
        read_frame(io, self.max_frame_bytes).await
    }

    async fn read_response<T>(
        &mut self,
        _: &Self::Protocol,
        io: &mut T,
    ) -> io::Result<Self::Response>
    where
        T: AsyncRead + Unpin + Send,
    {
        read_frame(io, self.max_frame_bytes).await
    }

    async fn write_request<T>(
        &mut self,
        _: &Self::Protocol,
        io: &mut T,
        req: Self::Request,
    ) -> io::Result<()>
    where
        T: AsyncWrite + Unpin + Send,
    {
        write_frame(io, &req, self.max_frame_bytes).await
    }

    async fn write_response<T>(
        &mut self,
        _: &Self::Protocol,
        io: &mut T,
        res: Self::Response,
    ) -> io::Result<()>
    where
        T: AsyncWrite + Unpin + Send,
    {
        write_frame(io, &res, self.max_frame_bytes).await
    }
}

pub type ChunkBehaviour = request_response::Behaviour<ChunkCodec>;

pub fn chunk_behaviour() -> ChunkBehaviour {
    let protocols = [(StreamProtocol::new(CHUNK_PROTOCOL), ProtocolSupport::Full)];
    let config = request_response::Config::default().with_request_timeout(CHUNK_REQUEST_TIMEOUT);
    request_response::Behaviour::with_codec(ChunkCodec::new(), protocols, config)
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures::io::Cursor;
    use libp2p::request_response::Codec as _;

    fn pseudo_random(len: usize) -> Vec<u8> {
        let mut state = 12345u64;
        (0..len)
            .map(|_| {
                state = state.wrapping_mul(6364136223846793005).wrapping_add(1);
                (state >> 33) as u8
            })
            .collect()
    }

    #[tokio::test]
    async fn two_mib_shard_roundtrip_does_not_expand() {
        let mut codec = ChunkCodec::new();
        let protocol = StreamProtocol::new(CHUNK_PROTOCOL);
        let data = pseudo_random(2 * 1024 * 1024);
        let request = ChunkProtocolRequest::Put {
            chunk_id: "a".repeat(64),
            data: data.clone(),
            voucher: Vec::new(),
        };

        let mut writer = Cursor::new(Vec::new());
        codec
            .write_request(&protocol, &mut writer, request.clone())
            .await
            .unwrap();
        let encoded = writer.into_inner();
        // serde_bytes keeps the CBOR byte string compact (no integer-array blowup).
        assert!(
            encoded.len() < data.len() + 4096,
            "encoded {} bytes for {} byte shard",
            encoded.len(),
            data.len()
        );

        let mut reader = Cursor::new(encoded);
        let decoded = codec.read_request(&protocol, &mut reader).await.unwrap();
        assert_eq!(decoded, request);
    }

    #[tokio::test]
    async fn get_request_and_chunk_response_roundtrip() {
        let mut codec = ChunkCodec::new();
        let protocol = StreamProtocol::new(CHUNK_PROTOCOL);

        let request = ChunkProtocolRequest::Get(ChunkRequest {
            chunk_id: "b".repeat(64),
            voucher: Vec::new(),
        });
        let mut writer = Cursor::new(Vec::new());
        codec
            .write_request(&protocol, &mut writer, request.clone())
            .await
            .unwrap();
        let decoded = codec
            .read_request(&protocol, &mut Cursor::new(writer.into_inner()))
            .await
            .unwrap();
        assert_eq!(decoded, request);

        let response = ChunkProtocolResponse::Chunk {
            chunk_id: "c".repeat(64),
            data: pseudo_random(4096),
        };
        let mut writer = Cursor::new(Vec::new());
        codec
            .write_response(&protocol, &mut writer, response.clone())
            .await
            .unwrap();
        let decoded = codec
            .read_response(&protocol, &mut Cursor::new(writer.into_inner()))
            .await
            .unwrap();
        assert_eq!(decoded, response);
    }

    #[tokio::test]
    async fn manifest_requests_and_responses_roundtrip() {
        let mut codec = ChunkCodec::new();
        let protocol = StreamProtocol::new(CHUNK_PROTOCOL);
        let lookup_key = "a".repeat(64);
        let request = ChunkProtocolRequest::GetManifest {
            lookup_key: lookup_key.clone(),
            voucher: Vec::new(),
        };
        let mut writer = Cursor::new(Vec::new());
        codec
            .write_request(&protocol, &mut writer, request.clone())
            .await
            .unwrap();
        let decoded = codec
            .read_request(&protocol, &mut Cursor::new(writer.into_inner()))
            .await
            .unwrap();
        assert_eq!(decoded, request);

        let blob = pseudo_random(4096);
        let response = ChunkProtocolResponse::ManifestBlob {
            lookup_key: lookup_key.clone(),
            blob: blob.clone(),
        };
        let mut writer = Cursor::new(Vec::new());
        codec
            .write_response(&protocol, &mut writer, response.clone())
            .await
            .unwrap();
        let decoded = codec
            .read_response(&protocol, &mut Cursor::new(writer.into_inner()))
            .await
            .unwrap();
        assert_eq!(decoded, response);

        let put = ChunkProtocolRequest::PutManifest {
            lookup_key,
            blob,
            voucher: vec![1, 2, 3],
        };
        let mut writer = Cursor::new(Vec::new());
        codec
            .write_request(&protocol, &mut writer, put.clone())
            .await
            .unwrap();
        let decoded = codec
            .read_request(&protocol, &mut Cursor::new(writer.into_inner()))
            .await
            .unwrap();
        assert_eq!(decoded, put);
    }

    #[tokio::test]
    async fn oversized_frames_are_rejected() {
        let protocol = StreamProtocol::new(CHUNK_PROTOCOL);
        let small_codec = ChunkCodec::with_max_frame_bytes(64);
        let big_data = pseudo_random(1024);

        let mut codec = small_codec.clone();
        let mut writer = Cursor::new(Vec::new());
        let err = codec
            .write_request(
                &protocol,
                &mut writer,
                ChunkProtocolRequest::Put {
                    chunk_id: "d".repeat(64),
                    data: big_data.clone(),
                    voucher: Vec::new(),
                },
            )
            .await
            .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);

        // Reading a frame larger than the limit is also rejected.
        let mut codec = ChunkCodec::new();
        let mut writer = Cursor::new(Vec::new());
        codec
            .write_response(
                &protocol,
                &mut writer,
                ChunkProtocolResponse::Error {
                    message: "x".repeat(200),
                },
            )
            .await
            .unwrap();
        let mut reader = Cursor::new(writer.into_inner());
        let err = small_codec
            .clone()
            .read_response(&protocol, &mut reader)
            .await
            .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
    }
}
