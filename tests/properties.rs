#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use bytes::Bytes;
use mac_screen_cast::h264::AvccNalRanges;
use mac_screen_cast::webrtc::{packetize_nal, packetize_nal_bytes, packetize_nal_bytes_into};
use proptest::prelude::*;

fn avcc_nal(nal: &[u8]) -> Vec<u8> {
    let mut out = (nal.len() as u32).to_be_bytes().to_vec();
    out.extend_from_slice(nal);
    out
}

fn reconstruct(packets: &[(Bytes, bool)], is_fua: bool) -> Vec<u8> {
    if !is_fua {
        return packets[0].0.to_vec();
    }
    let nal_type = packets[0].0[1] & 0x1f;
    let nri = packets[0].0[0] & 0x60;
    let mut out = vec![nri | nal_type];
    for (payload, _) in packets {
        out.extend_from_slice(&payload[2..]);
    }
    out
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(256))]

    #[test]
    fn avcc_ranges_round_trip_arbitrary_nals(
        nals in prop::collection::vec(prop::collection::vec(any::<u8>(), 1..64), 1..8),
    ) {
        let mut data = Vec::new();
        for nal in &nals {
            data.extend_from_slice(&avcc_nal(nal));
        }
        let parsed: Vec<Vec<u8>> = AvccNalRanges::new(&data)
            .map(|(range, _)| data[range].to_vec())
            .collect();
        prop_assert_eq!(parsed, nals);
        let last_flags: Vec<bool> = AvccNalRanges::new(&data).map(|(_, last)| last).collect();
        prop_assert_eq!(last_flags.iter().filter(|l| **l).count(), 1);
        prop_assert!(*last_flags.last().unwrap());
    }

    #[test]
    fn fua_packetizers_agree_and_reassemble(
        mut nal in prop::collection::vec(any::<u8>(), 1..4096),
        mtu in 4usize..1500,
        is_last_nal in any::<bool>(),
    ) {
        // H.264 NAL headers have forbidden_zero_bit = 0; FU-A preserves only
        // the NRI bits (0x60), not the forbidden bit.
        nal[0] &= 0x7f;
        let bytes_packets = packetize_nal_bytes(Bytes::from(nal.clone()), is_last_nal, mtu);
        let mut into_packets = Vec::new();
        packetize_nal_bytes_into(Bytes::from(nal.clone()), is_last_nal, mtu, &mut into_packets);
        prop_assert_eq!(&bytes_packets, &into_packets);

        let vec_packets = packetize_nal(nal.clone(), is_last_nal, mtu);
        prop_assert_eq!(vec_packets.len(), bytes_packets.len());
        for ((v, vl), (b, bl)) in vec_packets.iter().zip(bytes_packets.iter()) {
            prop_assert_eq!(v.as_slice(), &b[..]);
            prop_assert_eq!(vl, bl);
        }

        prop_assert!(bytes_packets.iter().all(|(p, _)| p.len() <= mtu));
        let reconstructed = reconstruct(&bytes_packets, nal.len() > mtu);
        prop_assert_eq!(reconstructed, nal);
        prop_assert_eq!(bytes_packets.last().unwrap().1, is_last_nal);
    }
}
