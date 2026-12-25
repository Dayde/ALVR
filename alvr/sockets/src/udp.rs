use super::{
    MultiplexedSocketReader, MultiplexedSocketWriter, ReconstructedPacket,
    SHARD_COMMON_PREFIX_SIZE, ShardPrefix, SocketConnectionConfig, StreamRecvQueues,
};
use crate::LOCAL_IP;
use alvr_common::{ConResult, HandleTryAgain, anyhow::Result};
use socket2::{MaybeUninitSlice, SockRef, Socket};
use std::ffi::c_int;
use std::{
    cmp::Ordering,
    collections::{HashMap, HashSet},
    io::Read,
    mem::MaybeUninit,
    net::{IpAddr, UdpSocket},
    ptr,
    sync::Arc,
    time::{Duration, Instant},
};

const PROBE_PACKET: &[u8] = b"ALVR_PRB";
const PROBE_ACK_PACKET: &[u8] = b"ALVR_ACK";
const PROBE_SEND_INTERVAL: Duration = Duration::from_millis(50);
const PROBE_ANSWER_INTERVAL: Duration = Duration::from_millis(250);

pub const SHARD_PREFIX_SIZE: usize = SHARD_COMMON_PREFIX_SIZE;

const MAX_IPV4_UDP_PAYLOAD_SIZE: usize = 65_507;

fn socket_peek(socket: &Socket, buffer: &mut [u8]) -> ConResult<usize> {
    #[cfg(windows)]
    const FLAGS: c_int = 0x02 | 0x8000; // MSG_PEEK | MSG_PARTIAL
    #[cfg(not(windows))]
    const FLAGS: c_int = 0x02 | 0x20; // MSG_PEEK | MSG_TRUNC

    let buffer =
        MaybeUninitSlice::new(unsafe { &mut *(ptr::from_mut(buffer) as *mut [MaybeUninit<u8>]) });
    // NB: Using the non vectored call doesn't seem to work
    Ok(socket
        .recv_vectored_with_flags(&mut [buffer], FLAGS)
        .handle_try_again()?
        .0)
}

pub fn bind(local_port: u16, peer_ip: IpAddr, peer_port: u16) -> Result<UdpSocket> {
    let socket = UdpSocket::bind((LOCAL_IP, local_port))?;
    socket.connect((peer_ip, peer_port))?;

    Ok(socket)
}

pub fn probe_peer(socket: &UdpSocket, timeout: Duration) -> Result<bool> {
    socket.set_read_timeout(Some(PROBE_SEND_INTERVAL))?;

    let deadline = Instant::now() + timeout;
    let mut next_probe_instant = Instant::now();
    let mut buffer = [0; SHARD_PREFIX_SIZE];
    while Instant::now() < deadline {
        if Instant::now() >= next_probe_instant {
            socket.send(PROBE_PACKET).ok();
            next_probe_instant = Instant::now() + PROBE_SEND_INTERVAL;
        }

        if let Ok(size) = socket.recv(&mut buffer)
            && &buffer[..size] == PROBE_ACK_PACKET
        {
            return Ok(true);
        }
    }

    Ok(false)
}

pub fn answer_probes(socket: &UdpSocket, timeout: Duration) -> Result<()> {
    socket.set_read_timeout(Some(PROBE_SEND_INTERVAL))?;

    let peek_socket = SockRef::from(socket);
    let mut deadline = Instant::now() + timeout;
    let mut buffer = [0; SHARD_PREFIX_SIZE];
    while Instant::now() < deadline {
        let Ok(size) = socket_peek(&peek_socket, &mut buffer) else {
            continue;
        };

        if buffer.get(..size) != Some(PROBE_PACKET) {
            break;
        }

        socket.recv(&mut buffer).ok();
        socket.send(PROBE_ACK_PACKET).ok();

        deadline = deadline.min(Instant::now() + PROBE_ANSWER_INTERVAL);
    }

    Ok(())
}

#[cfg(windows)]
fn enable_segmentation_offload(socket: &Socket, datagram_size: usize) -> bool {
    use std::os::windows::io::AsRawSocket;
    use windows_sys::Win32::Networking::WinSock::{IPPROTO_UDP, UDP_SEND_MSG_SIZE, setsockopt};

    let datagram_size = datagram_size as u32;
    let result = unsafe {
        setsockopt(
            socket.as_raw_socket() as _,
            IPPROTO_UDP,
            UDP_SEND_MSG_SIZE,
            ptr::from_ref(&datagram_size).cast(),
            size_of_val(&datagram_size) as _,
        )
    };

    result == 0
}

#[cfg(not(windows))]
fn enable_segmentation_offload(_: &Socket, _: usize) -> bool {
    false
}

pub struct MultiplexedUdpWriter {
    inner: Arc<Socket>,
    max_packet_size: usize,
    max_send_size: usize,
}

impl MultiplexedSocketWriter for MultiplexedUdpWriter {
    fn payload_offset(&self) -> usize {
        SHARD_PREFIX_SIZE
    }

    fn send(&self, stream_id: u16, packet_index: u32, buffer: &mut Vec<u8>) -> Result<()> {
        let mut datagrams = vec![];

        super::send_sharded(
            buffer,
            SHARD_PREFIX_SIZE,
            self.max_packet_size,
            stream_id,
            packet_index,
            |shard| {
                if datagrams.len() + shard.len() > self.max_send_size {
                    self.inner.send(&datagrams)?;
                    datagrams.clear();
                }
                datagrams.extend_from_slice(shard);

                Ok(())
            },
        )?;

        self.inner.send(&datagrams)?;

        Ok(())
    }
}

struct InProgressPacket {
    buffer: Vec<u8>,
    packet_size: usize,
    shards_count: usize,
    received_shard_indices: HashSet<usize>,
}

pub struct MultiplexedUdpReader {
    inner: Arc<Socket>,
    datagram: Vec<u8>,
    in_progress_packets: HashMap<u16, HashMap<u32, InProgressPacket>>,
}

impl MultiplexedSocketReader for MultiplexedUdpReader {
    fn payload_offset(&self) -> usize {
        0
    }

    fn recv(&mut self, stream_queues: &HashMap<u16, StreamRecvQueues>) -> ConResult {
        let max_shard_data_size = self.datagram.len() - SHARD_PREFIX_SIZE;

        let received_size = self
            .inner
            .as_ref()
            .read(&mut self.datagram)
            .handle_try_again()?;
        let Some((prefix, shard)) =
            self.datagram[..received_size].split_at_checked(SHARD_PREFIX_SIZE)
        else {
            return alvr_common::try_again();
        };

        // The values obtained from the prefix (stream ID, packet index, shards count, shard index)
        // could be corrupted somehow. This method has safety checks against corrupted values and
        // the relative packet would be discarded.
        let ShardPrefix {
            stream_id,
            packet_index,
            shards_count: maybe_shards_count,
            shard_index,
        } = ShardPrefix::read(prefix);

        if maybe_shards_count == 0 {
            return alvr_common::try_again();
        }

        let Some(queues) = stream_queues.get(&stream_id) else {
            return alvr_common::try_again();
        };
        let in_progress_packets = self.in_progress_packets.entry(stream_id).or_default();

        let in_progress_packet = if let Some(packet) = in_progress_packets.get_mut(&packet_index) {
            packet
        } else if let Some(mut buffer) = queues.used_buffer_receiver.try_recv().ok().or_else(|| {
            // By default, try to dequeue a used buffer. In case none were found, recycle one of the
            // in progress packets, chances are these buffers are "dead" because one of their shards
            // has been dropped by the network.
            let idx = *in_progress_packets.iter().next()?.0;
            Some(in_progress_packets.remove(&idx).unwrap().buffer)
        }) {
            // The first shard prefix will dictate the actual number of shards of the packet. The
            // size is an upper bound: we don't know yet the exact size, the last shard could be
            // smaller than max_shard_data_size
            buffer.resize(max_shard_data_size * maybe_shards_count, 0);

            in_progress_packets
                .entry(packet_index)
                .or_insert(InProgressPacket {
                    buffer,
                    packet_size: 0,
                    shards_count: maybe_shards_count,
                    // todo: find a way to skipping this allocation
                    received_shard_indices: HashSet::with_capacity(maybe_shards_count),
                })
        } else {
            // This branch may be hit in case the thread related to the stream hangs for some reason
            return alvr_common::try_again();
        };

        if shard_index >= in_progress_packet.shards_count
            || !in_progress_packet
                .received_shard_indices
                .insert(shard_index)
        {
            return alvr_common::try_again();
        }

        let shard_start = shard_index * max_shard_data_size;
        let shard_end = shard_start + shard.len();
        in_progress_packet.buffer[shard_start..shard_end].copy_from_slice(shard);
        in_progress_packet.packet_size = usize::max(in_progress_packet.packet_size, shard_end);

        // Check if packet is complete (and not dummy) and send
        if in_progress_packet.received_shard_indices.len() == in_progress_packet.shards_count {
            if let Some(mut packet) = in_progress_packets.remove(&packet_index) {
                packet.buffer.truncate(packet.packet_size);

                queues
                    .packet_queue
                    .send(ReconstructedPacket {
                        index: packet_index,
                        buffer: packet.buffer,
                    })
                    .ok();
            }

            // Discard older in-progress packets
            while let Some((idx, _)) = in_progress_packets
                .iter()
                .find(|(idx, _)| super::wrapping_cmp(**idx, packet_index) == Ordering::Less)
            {
                let idx = *idx; // fix borrow rule
                let packet = in_progress_packets.remove(&idx).unwrap();

                // Recycle buffer
                queues.used_buffer_sender.send(packet.buffer).ok();
            }
        }

        Ok(())
    }
}

pub fn split_multiplexed(
    socket: UdpSocket,
    config: &SocketConnectionConfig,
) -> Result<(MultiplexedUdpWriter, MultiplexedUdpReader)> {
    let socket = Arc::new(Socket::from(socket));
    crate::configure_socket(&socket, config)?;

    let datagrams_per_send = if enable_segmentation_offload(&socket, config.max_packet_size) {
        usize::max(MAX_IPV4_UDP_PAYLOAD_SIZE / config.max_packet_size, 1)
    } else {
        1
    };

    let writer = MultiplexedUdpWriter {
        inner: Arc::clone(&socket),
        max_packet_size: config.max_packet_size,
        max_send_size: datagrams_per_send * config.max_packet_size,
    };

    let reader = MultiplexedUdpReader {
        inner: socket,
        datagram: vec![0; config.max_packet_size],
        in_progress_packets: HashMap::new(),
    };

    Ok((writer, reader))
}
