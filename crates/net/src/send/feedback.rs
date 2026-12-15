//! Feedback on SSRC zero is shared by all senders on the connection.
use super::Transport;
use std::time::Duration;
use tokio_util::sync::CancellationToken;
use webrtc::rtcp::packet::Packet;
use webrtc::rtcp::payload_feedbacks::receiver_estimated_maximum_bitrate::ReceiverEstimatedMaximumBitrate;
use webrtc::rtcp::raw_packet::RawPacket;
use webrtc::rtcp::transport_feedbacks::transport_layer_cc::TransportLayerCc;
use webrtc::rtp_transceiver::rtp_sender::RTCRtpSender;

#[derive(Debug, PartialEq, Eq)]
pub enum ForwarderFeedback {
    Limit(u32),
    LowLayer(Vec<String>),
}

pub fn spawn_connection_feedback(
    sender: &RTCRtpSender,
    transport: Transport,
    cancel: CancellationToken,
    forwarder: Option<Box<dyn Fn(ForwarderFeedback) + Send + Sync>>,
) -> tokio::task::JoinHandle<()> {
    let dtls = sender.transport();
    tokio::spawn(async move {
        let stream = loop {
            if cancel.is_cancelled() {
                return;
            }
            if let Some(stream) = dtls.rtcp_read_stream(0).await {
                break stream;
            }
            tokio::select! {
                _ = cancel.cancelled() => return,
                _ = tokio::time::sleep(Duration::from_millis(20)) => {}
            }
        };
        let mut bytes = vec![0u8; 65536];
        loop {
            let reports = tokio::select! {
                _ = cancel.cancelled() => break,
                reports = stream.read_rtcp(&mut bytes) => reports,
            };
            if !dispatch(reports, |cc| transport.feedback(cc), forwarder.as_deref()) {
                break;
            }
        }
    })
}

fn dispatch(
    reports: Result<Vec<Box<dyn Packet + Send + Sync>>, webrtc_srtp::Error>,
    mut twcc: impl FnMut(&TransportLayerCc),
    forwarder: Option<&(dyn Fn(ForwarderFeedback) + Send + Sync)>,
) -> bool {
    let reports = match reports {
        Ok(reports) => reports,
        // A parse failure consumes one datagram; the SRTCP stream is still usable.
        Err(webrtc_srtp::Error::Rtcp(error)) => {
            tracing::debug!(%error, "discarded malformed transport feedback");
            return true;
        }
        Err(_) => return false,
    };
    for report in reports {
        let packet = report.as_any();
        if let Some(feedback) = packet.downcast_ref::<TransportLayerCc>() {
            twcc(feedback);
        } else if let Some(notify) = forwarder {
            if let Some(remb) = packet.downcast_ref::<ReceiverEstimatedMaximumBitrate>() {
                notify(ForwarderFeedback::Limit(remb.bitrate as u32));
            } else if let Some(sessions) = packet
                .downcast_ref::<RawPacket>()
                .and_then(farwing_rtc_wire::layers::parse)
            {
                notify(ForwarderFeedback::LowLayer(sessions));
            }
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;
    use webrtc::rtcp::packet::{marshal, unmarshal};

    #[test]
    fn malformed_datagram_does_not_end_connection_feedback() -> anyhow::Result<()> {
        let bad = unmarshal(&mut &[0x80, 205, 0, 5][..]);
        assert!(bad.is_err());
        assert!(dispatch(bad.map_err(Into::into), |_| unreachable!(), None));
        let mut packet = marshal(&[
            Box::new(TransportLayerCc {
                base_sequence_number: 123,
                ..Default::default()
            }),
            Box::new(ReceiverEstimatedMaximumBitrate {
                bitrate: 800_000.0,
                ..Default::default()
            }),
            Box::new(farwing_rtc_wire::layers::report(&["guest".to_owned()])),
        ])?;
        let mut sequences = Vec::new();
        let events = Mutex::new(Vec::new());
        assert!(dispatch(
            Ok(unmarshal(&mut packet)?),
            |cc| sequences.push(cc.base_sequence_number),
            Some(&|event| events.lock().unwrap().push(event)),
        ));
        assert_eq!(sequences, [123]);
        assert_eq!(
            events.into_inner().unwrap(),
            [
                ForwarderFeedback::Limit(800_000),
                ForwarderFeedback::LowLayer(vec!["guest".to_owned()]),
            ]
        );
        assert!(!dispatch(
            Err(webrtc_srtp::Error::SessionEof),
            |_| unreachable!(),
            None,
        ));
        Ok(())
    }
}
