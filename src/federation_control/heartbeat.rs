// Owns symmetric authenticated heartbeat deadlines and freshness sequencing.
// Does not carry commands or refresh liveness from RPCs. New A1 control FSM.

use crate::federation_attestation::federation_attest_satellite;
use crate::federation_control::settings::FederationControlEnd;
use crate::federation_crypto::{
    federation_auth_refused, federation_control_read_frame, federation_control_write_frame,
    federation_decode, federation_encode, federation_mac, federation_random, federation_verify_mac,
};
use crate::federation_link::FederationChannel;
use crate::federation_rpc::federation_transport_unavailable;
use crate::federation_runtime::federation_wait_stop;
use crate::federation_runtime_io::FederationControlIo;
use crate::federation_security_context::FederationSecurityContext;
use crate::federation_security_install::FederationControlGuard;
use crate::wire::ApiError;
use anyhow::Result;
use std::sync::Arc;
use std::sync::atomic::Ordering;

fn federation_control_sequence(bytes: &[u8]) -> Result<u64, ApiError> {
    let array: [u8; 8] = bytes.try_into().map_err(|_| federation_auth_refused())?;
    Ok(u64::from_be_bytes(array))
}

pub(crate) async fn federation_control_satellite(
    channel: FederationChannel,
    mut io: FederationControlIo,
) {
    let (context, _guard) = match federation_attest_satellite(&channel, &mut io).await {
        Ok(value) => value,
        Err(_) => return,
    };
    federation_control_satellite_established(&channel, &mut io, &context).await;
}

// The caller retains the installed context's guard while receiving control.
pub(crate) async fn federation_control_satellite_established(
    channel: &FederationChannel,
    mut io: &mut FederationControlIo,
    context: &Arc<FederationSecurityContext>,
) {
    let settings = &channel.control;
    let mut terminal = FederationControlEnd {
        channel: &channel,
        context: &context,
        reason: "controlTaskDropped",
        io_kind: None,
        sequence: 0,
    };
    let mut deadline = settings.clock.now() + settings.timeout;
    let mut last_sequence = 0;
    let mut retired = context.retired.subscribe();
    loop {
        if *retired.borrow() {
            terminal.reason = "controlContextChanged";
            break;
        }
        let frame = tokio::select! {
            biased;
            _ = retired.changed() => { terminal.reason = "controlContextChanged"; break; },
            _ = settings.clock.deadline(deadline) => { terminal.reason = "controlExpired"; break; },
            result = federation_control_read_frame(&mut io) => match result {
                Ok(frame) => frame,
                Err(failure) => { let _ = terminal.frame_failure(failure); break; },
            },
        };
        if channel.security_current(&context).is_err() {
            terminal.reason = "controlSecurityCurrentMismatch";
            break;
        }
        let fields = match federation_decode(&frame, b"termal-hb-req-v1", 3) {
            Ok(fields) => fields,
            Err(_) => {
                terminal.reason = "controlFrameDecodeInvalid";
                break;
            }
        };
        let sequence = match federation_control_sequence(fields[0]) {
            Ok(value) => value,
            Err(_) => {
                terminal.reason = "controlSequenceInvalid";
                break;
            }
        };
        context
            .last_control_sequence
            .store(sequence, Ordering::SeqCst);
        let valid = fields[1].len() == 16
            && federation_verify_mac(
                &context.keys[4],
                &[b"hb-req", &context.transcript, fields[0], fields[1]],
                fields[2],
            )
            .is_ok();
        if !valid || sequence <= last_sequence {
            settings.observe("requestRefused", sequence);
            continue;
        }
        if settings.clock.now() >= deadline {
            terminal.reason = "controlExpired";
            break;
        }
        last_sequence = sequence;
        terminal.sequence = sequence;
        deadline = settings.clock.now() + settings.timeout;
        let tag = match federation_mac(
            &context.keys[5],
            &[b"hb-resp", &context.transcript, fields[0], fields[1]],
        ) {
            Ok(tag) => tag,
            Err(_) => {
                terminal.reason = "controlMacError";
                break;
            }
        };
        let response = federation_encode(b"termal-hb-resp-v1", &[fields[0], &tag]);
        let result = tokio::select! {
            biased;
            _ = settings.clock.deadline(deadline) => { terminal.reason = "controlExpired"; break; },
            result = federation_control_write_frame(&mut io, &response) => result,
        };
        if let Err(failure) = result {
            let _ = terminal.frame_failure(failure);
            break;
        }
        // Central sends this authenticated challenge only after its durable
        // install. Keep incoming control live while ordinary RPCs await it.
        context.record_accepted_heartbeat(sequence, settings.clock.now());
        context.outgoing_rpc_ready.store(true, Ordering::SeqCst);
        settings.observe("requestAccepted", sequence);
    }
    // The owned guard withdraws only this context/UUID, including EOF and
    // expiry. A delayed old task cannot fence a newer successful handshake.
}

pub(crate) async fn federation_control_central(
    channel: FederationChannel,
    io: FederationControlIo,
    context: Arc<FederationSecurityContext>,
    _guard: FederationControlGuard,
    mut stop: tokio::sync::watch::Receiver<bool>,
    ready: tokio::sync::oneshot::Sender<()>,
) -> Result<(), ApiError> {
    let (mut reader, mut writer) = tokio::io::split(io);
    let settings = &channel.control;
    let mut terminal = FederationControlEnd {
        channel: &channel,
        context: &context,
        reason: "controlTaskDropped",
        io_kind: None,
        sequence: 0,
    };
    let mut deadline = settings.clock.now() + settings.timeout;
    let mut next_send = settings.clock.now();
    let mut sequence = 0_u64;
    let mut outstanding: Option<(u64, [u8; 16])> = None;
    let mut ready = Some(ready);
    let mut retired = context.retired.subscribe();
    loop {
        let frame = federation_control_read_frame(&mut reader);
        tokio::pin!(frame);
        // Retain a partially read frame across the send timer. Dropping and
        // restarting read_exact here would reopen an ambiguous frame boundary.
        let frame = loop {
            if *retired.borrow() {
                terminal.reason = "controlContextChanged";
                return Err(federation_auth_refused());
            }
            if channel.security_current(&context).is_err() {
                terminal.reason = "controlSecurityCurrentMismatch";
                return Err(federation_auth_refused());
            }
            tokio::select! {
                biased;
                _ = federation_wait_stop(&mut stop) => { terminal.reason = "controlStopped"; return Ok(()); },
                _ = retired.changed() => { terminal.reason = "controlContextChanged"; return Err(federation_auth_refused()); },
                _ = settings.clock.deadline(deadline) => { terminal.reason = "controlExpired"; return Err(federation_transport_unavailable()); },
                _ = settings.clock.deadline(next_send), if outstanding.is_none() => {
                    sequence = sequence.checked_add(1).ok_or_else(|| {
                        terminal.reason = "controlSequenceExhausted";
                        federation_auth_refused()
                    })?;
                    terminal.sequence = sequence;
                    let challenge = federation_random::<16>().map_err(|error| {
                        terminal.reason = "controlRandomUnavailable";
                        error
                    })?;
                    let number = sequence.to_be_bytes();
                    let tag = federation_mac(&context.keys[4], &[b"hb-req", &context.transcript, &number, &challenge]).map_err(|error| {
                        terminal.reason = "controlMacError";
                        error
                    })?;
                    let request = federation_encode(b"termal-hb-req-v1", &[&number, &challenge, &tag]);
                    tokio::select! {
                        biased;
                        _ = federation_wait_stop(&mut stop) => { terminal.reason = "controlStopped"; return Ok(()); },
                        _ = retired.changed() => { terminal.reason = "controlContextChanged"; return Err(federation_auth_refused()); },
                        _ = settings.clock.deadline(deadline) => { terminal.reason = "controlExpired"; return Err(federation_transport_unavailable()); },
                        result = federation_control_write_frame(&mut writer, &request) => {
                            result.map_err(|failure| terminal.frame_failure(failure))?;
                        },
                    }
                    outstanding = Some((sequence, challenge));
                },
                result = &mut frame => break result.map_err(|failure| terminal.frame_failure(failure))?,
            }
        };
        let fields = federation_decode(&frame, b"termal-hb-resp-v1", 2).map_err(|error| {
            terminal.reason = "controlFrameDecodeInvalid";
            error
        })?;
        let received = federation_control_sequence(fields[0]).map_err(|error| {
            terminal.reason = "controlSequenceInvalid";
            error
        })?;
        context
            .last_control_sequence
            .store(received, Ordering::SeqCst);
        let valid = outstanding.as_ref().is_some_and(|(number, challenge)| {
            received == *number
                && federation_verify_mac(
                    &context.keys[5],
                    &[b"hb-resp", &context.transcript, fields[0], challenge],
                    fields[1],
                )
                .is_ok()
        });
        if !valid || settings.clock.now() >= deadline {
            settings.observe("replyRefused", received);
            continue;
        }
        channel.security_current(&context).map_err(|error| {
            terminal.reason = "controlSecurityCurrentMismatch";
            error
        })?;
        outstanding = None;
        let accepted_at = settings.clock.now();
        deadline = accepted_at + settings.timeout;
        next_send = settings.clock.now() + settings.interval;
        context.record_accepted_heartbeat(received, accepted_at);
        if let Some(ready) = ready.take() {
            let _ = ready.send(());
        }
        settings.observe("replyAccepted", received);
    }
}
