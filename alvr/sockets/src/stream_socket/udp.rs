use super::{
    MultiplexedSocketReader, MultiplexedSocketWriter, ReconstructedPacket, StreamRecvQueues,
};
use crate::LOCAL_IP;
use alvr_common::{ConResult, HandleTryAgain, anyhow::Result};
use alvr_session::{DscpTos, SocketBufferConfig};
use std::{
    cmp::Ordering,
    collections::{HashMap, HashSet},
    mem,
    net::{IpAddr, UdpSocket},
    time::Duration,
};

pub const SHARD_PREFIX_SIZE: usize = mem::size_of::<u16>() // stream ID
    + mem::size_of::<u32>() // packet index
    + mem::size_of::<u32>() // shards count
    + mem::size_of::<u32>(); // shards index

// Maximum payload of an IPv4 UDP datagram, which also limits a send call split in datagrams
const MAX_SEND_SIZE: usize = 65_507;

// Some Wi-Fi links hold the last datagrams of a burst until more traffic comes. These are held in
// place of the end of a video frame, and the receiver drops them: they have no full shard prefix.
const TRAILING_DATAGRAMS: usize = 4;
const TRAILING_DATAGRAM: [u8; 1] = [0];

// Create tokio socket, convert to socket2, apply settings, convert back to tokio. This is done to
// let tokio set all the internal parameters it needs from the start.
pub fn bind(
    port: u16,
    dscp: Option<DscpTos>,
    buffer_config: SocketBufferConfig,
) -> Result<UdpSocket> {
    let socket = UdpSocket::bind((LOCAL_IP, port))?.into();

    crate::set_socket_buffers(&socket, buffer_config).ok();
    crate::set_dscp(&socket, dscp);

    Ok(socket.into())
}

pub fn connect(socket: &UdpSocket, peer_ip: IpAddr, port: u16, timeout: Duration) -> Result<()> {
    socket.connect((peer_ip, port))?;
    socket.set_read_timeout(Some(timeout))?;

    Ok(())
}

// Makes the system cut the data of each send call in datagrams of `datagram_size` bytes. Returns
// false if it does not support this.
#[cfg(windows)]
fn enable_segmentation_offload(socket: &UdpSocket, datagram_size: usize) -> bool {
    use std::os::windows::io::AsRawSocket;
    use windows_sys::Win32::Networking::WinSock::{IPPROTO_UDP, UDP_SEND_MSG_SIZE, setsockopt};

    let datagram_size = datagram_size as u32;
    let result = unsafe {
        setsockopt(
            socket.as_raw_socket() as _,
            IPPROTO_UDP,
            UDP_SEND_MSG_SIZE,
            std::ptr::from_ref(&datagram_size).cast(),
            mem::size_of_val(&datagram_size) as _,
        )
    };

    result == 0
}

#[cfg(not(windows))]
fn enable_segmentation_offload(_: &UdpSocket, _: usize) -> bool {
    false
}

pub struct MultiplexedUdpWriter {
    inner: UdpSocket,
    max_packet_size: usize,
    datagrams_per_send: usize,
    datagrams: Vec<u8>,
}

impl MultiplexedSocketWriter for MultiplexedUdpWriter {
    fn payload_offset(&self) -> usize {
        SHARD_PREFIX_SIZE
    }

    fn send(&mut self, stream_id: u16, packet_index: u32, buffer: &mut Vec<u8>) -> Result<()> {
        let shards = buffer[SHARD_PREFIX_SIZE..].chunks(self.max_packet_size - SHARD_PREFIX_SIZE);
        let shards_count = shards.len() as u32;

        self.datagrams.clear();
        for (shard_index, shard) in shards.enumerate() {
            self.datagrams.extend(stream_id.to_le_bytes());
            self.datagrams.extend(packet_index.to_le_bytes());
            self.datagrams.extend(shards_count.to_le_bytes());
            self.datagrams.extend((shard_index as u32).to_le_bytes());
            self.datagrams.extend(shard);
        }

        for datagrams in self
            .datagrams
            .chunks(self.max_packet_size * self.datagrams_per_send)
        {
            self.inner.send(datagrams)?;
        }

        if stream_id == alvr_packets::VIDEO {
            for _ in 0..TRAILING_DATAGRAMS {
                self.inner.send(&TRAILING_DATAGRAM).ok();
            }
        }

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
    inner: UdpSocket,
    datagram: Vec<u8>,
    in_progress_packets: HashMap<u16, HashMap<u32, InProgressPacket>>,
}

impl MultiplexedSocketReader for MultiplexedUdpReader {
    fn payload_offset(&self) -> usize {
        0
    }

    fn recv(&mut self, stream_queues: &HashMap<u16, StreamRecvQueues>) -> ConResult {
        let max_shard_data_size = self.datagram.len() - SHARD_PREFIX_SIZE;

        let received_size = self.inner.recv(&mut self.datagram).handle_try_again()?;
        let Some((prefix, shard)) =
            self.datagram[..received_size].split_at_checked(SHARD_PREFIX_SIZE)
        else {
            return alvr_common::try_again();
        };

        // The values obtained from the prefix (stream ID, packet index, shards count, shard index)
        // could be corrupted somehow. This method has safety checks against corrupted values and
        // the relative packet would be discarded.
        let stream_id = u16::from_le_bytes(prefix[0..2].try_into().unwrap());
        let packet_index = u32::from_le_bytes(prefix[2..6].try_into().unwrap());
        let maybe_shards_count = u32::from_le_bytes(prefix[6..10].try_into().unwrap()) as usize;
        let shard_index = u32::from_le_bytes(prefix[10..14].try_into().unwrap()) as usize;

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
    max_packet_size: usize,
) -> Result<(
    Box<dyn MultiplexedSocketWriter + Send>,
    Box<dyn MultiplexedSocketReader + Send>,
)> {
    let datagrams_per_send = if enable_segmentation_offload(&socket, max_packet_size) {
        usize::max(MAX_SEND_SIZE / max_packet_size, 1)
    } else {
        1
    };
    let writer = MultiplexedUdpWriter {
        inner: socket.try_clone()?,
        max_packet_size,
        datagrams_per_send,
        datagrams: vec![],
    };

    let reader = MultiplexedUdpReader {
        inner: socket,
        datagram: vec![0; max_packet_size],
        in_progress_packets: HashMap::new(),
    };

    Ok((Box::new(writer), Box::new(reader)))
}
