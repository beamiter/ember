//! Production reply provenance. Model-only legacy feeds remain unchanged.
use super::*;
use crate::output_batch::ReplyOwner;
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ReplyDestination {
    Legacy,
    Unknown,
    Known(ReplyOwner),
}
#[derive(Debug, Clone)]
pub(crate) struct OwnedProtocolReply {
    pub destination: ReplyDestination,
    pub bytes: Vec<u8>,
}
impl TerminalState {
    pub(crate) fn enable_reply_ownership(&mut self) {
        self.reply_ownership = true;
    }
    pub(crate) fn protocol_reply_destination(&self) -> ReplyDestination {
        if !self.reply_ownership {
            ReplyDestination::Legacy
        } else {
            self.current_reply_owner
                .map_or(ReplyDestination::Unknown, ReplyDestination::Known)
        }
    }
    pub(crate) fn take_clipboard_reply_destination(&mut self) -> ReplyDestination {
        self.clipboard_reply_destination
            .take()
            .unwrap_or_else(|| self.protocol_reply_destination())
    }
    pub(crate) fn capture_host_protocol_output(&mut self) {
        let destination = self.protocol_reply_destination();
        self.capture_protocol_output(destination);
    }
    fn capture_protocol_output(&mut self, destination: ReplyDestination) {
        let bytes = self.get_output();
        if bytes.is_empty() {
            return;
        }
        if destination == ReplyDestination::Unknown {
            self.dropped_unowned_replies = self
                .dropped_unowned_replies
                .saturating_add(bytes.len() as u64);
            return;
        }
        // Same bytes and per-message upper bound as the existing response FIFO.
        const BYTE_CAP: usize = 48 * 1024 * 1024;
        const ENTRY_CAP: usize = 1024;
        let total: usize = self
            .owned_protocol_output
            .iter()
            .map(|reply| reply.bytes.len())
            .sum();
        if bytes.len() > BYTE_CAP.saturating_sub(total)
            || self.owned_protocol_output.len() >= ENTRY_CAP
        {
            self.dropped_unowned_replies = self
                .dropped_unowned_replies
                .saturating_add(bytes.len() as u64);
            return;
        }
        if let Some(last) = self
            .owned_protocol_output
            .back_mut()
            .filter(|last| last.destination == destination)
        {
            last.bytes.extend(bytes);
        } else {
            self.owned_protocol_output
                .push_back(OwnedProtocolReply { destination, bytes });
        }
    }
    pub(crate) fn restore_protocol_output(
        &mut self,
        destination: ReplyDestination,
        mut bytes: Vec<u8>,
    ) {
        if self.reply_ownership {
            if destination == ReplyDestination::Unknown {
                return;
            }
            let total: usize = self
                .owned_protocol_output
                .iter()
                .map(|reply| reply.bytes.len())
                .sum();
            if bytes.len() > (48 * 1024 * 1024usize).saturating_sub(total)
                || self.owned_protocol_output.len() >= 1024
            {
                self.dropped_unowned_replies = self
                    .dropped_unowned_replies
                    .saturating_add(bytes.len() as u64);
                return;
            }
            self.owned_protocol_output
                .push_front(OwnedProtocolReply { destination, bytes });
        } else {
            bytes.append(&mut self.output_buffer);
            self.output_buffer = bytes;
        }
    }
    pub(crate) fn has_owned_protocol_output(&self) -> bool {
        !self.owned_protocol_output.is_empty()
    }
    pub(crate) fn process_owned_output_fragment(
        &mut self,
        fragment: crate::output_batch::OutputFragment<'_>,
    ) {
        self.capture_host_protocol_output();
        let owner = fragment.origin.and_then(|origin| origin.reply_owner);
        let pending = self.vt.parser.legacy_pending_control();
        let effective = if pending && self.control_reply_owner != owner {
            None
        } else {
            owner
        };
        let before52 = self.osc52.pending_queries.len();
        let before5522 = self.osc5522.pending_clipboard_requests.len();
        self.reply_fragment_active = true;
        self.process_batch(fragment.bytes);
        self.reply_fragment_active = false;
        let destination = effective.map_or(ReplyDestination::Unknown, ReplyDestination::Known);
        self.capture_protocol_output(destination);
        if self.osc52.pending_queries.len() > before52
            || self.osc5522.pending_clipboard_requests.len() > before5522
        {
            self.clipboard_reply_destination = Some(match self.clipboard_reply_destination {
                None => destination,
                Some(old) if old == destination => old,
                _ => ReplyDestination::Unknown,
            });
        }
        self.control_reply_owner = self
            .vt
            .parser
            .legacy_pending_control()
            .then_some(effective)
            .flatten();
        self.current_reply_owner = owner;
    }
}
