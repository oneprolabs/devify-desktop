use super::*;

impl Gap {
    pub(crate) fn new(
        chat: &str,
        item: &media::MediaItem,
        key: &str,
        reason: Option<RecoveryKind>,
    ) -> Self {
        Self {
            chat: chat.to_owned(),
            reference: MessageRef {
                local_id: item.local_id,
                time: item.time,
                source_shard: item.source_shard.clone(),
            },
            key: key.to_owned(),
            server_id: item.server_id,
            kind: if item.kind == "voice" {
                "audio".into()
            } else {
                item.kind.clone()
            },
            part: format!("{}-{}", item.kind, item.local_id),
            reason: reason.unwrap_or(RecoveryKind::TemporaryFile),
            retry_at: 0,
            attempts: 0,
            original_until: None,
            missing: None,
            decode_failed: false,
        }
    }

    pub(crate) fn with_decode_failure(mut self, failed: bool) -> Self {
        self.decode_failed = failed;
        self
    }

    // Freeze the selection before sending, never from settings at receipt time.
    pub(crate) fn remember_range(&mut self, s: &AppSettings, owner: &UploadOwner) {
        self.original_until = bounds(s, owner, &self.chat).1;
    }

    pub(super) fn same(&self, other: &Gap) -> bool {
        self.chat == other.chat
            && self.key == other.key
            && self.part == other.part
            && self.reference == other.reference
            && self.server_id == other.server_id
    }

    pub(super) fn allowed(&self, s: &AppSettings, owner: &UploadOwner) -> bool {
        let (since, until) = bounds(s, owner, &self.chat);
        permitted(s, owner, &self.chat)
            && (s.backup.attachments == "all"
                || s.backup.attachments == "images" && self.kind == "image")
            && (history::within_window(s, owner, &self.chat, self.reference.time)
                // A confirmed upload proves coverage of this exact message only.
                || until.is_some() && self.original_until == until
                    && since.is_none_or(|t| self.reference.time >= t))
    }
}

impl Work {
    /// A part repair may only target a message already present in this
    /// account's namespace. Never turn a missing receipt into a new message.
    pub(crate) fn verify_target(
        &self,
        cache: &Path,
        keys: &LegacyUploadKeys,
    ) -> Result<(), String> {
        let Self::Attachment(gap) = self else {
            return Ok(());
        };
        let rows =
            query::messages_selected(cache, &gap.chat, std::slice::from_ref(&gap.reference))?;
        let [m] = rows.as_slice() else {
            return Err("附件所属消息已变化。".into());
        };
        if m.server_id != gap.server_id
            || m.time != gap.reference.time
            || m.source_shard != gap.reference.source_shard
            || m.local_id != gap.reference.local_id
        {
            return Err("附件所属消息已变化。".into());
        }
        let known = keys.get(&gap.chat).is_some_and(|keys| {
            if gap.key == format!("src:{}", m.local_id) {
                keys.legacy.get(&m.local_id) == Some(&Some(m.time))
            } else {
                keys.stable.contains(&gap.key)
            }
        });
        if !known {
            return Err("尚未核实附件所属的云端消息。".into());
        }
        Ok(())
    }

    pub(crate) fn limit_package(&self, p: &mut PreparedUpload) -> Result<(), String> {
        let Self::Attachment(gap) = self else {
            return Ok(());
        };
        if p.messages.len() != 1
            || p.messages[0]["message_key"] != gap.key
            || p.messages[0]["conversation_id"] != gap.chat
        {
            return Err("附件绑定的消息标识已变化。".into());
        }
        p.parts.retain(|part| {
            part["message_key"] == gap.key
                && part["conversation_id"] == gap.chat
                && part["part_key"] == gap.part
                && part["kind"] == gap.kind
                && part["upload_item_path"].is_string()
        });
        let [part] = p.parts.as_slice() else {
            let decode = p
                .wechat_missing
                .iter()
                .any(|other| gap.same(other) && other.decode_failed);
            return Err(if decode {
                local::DECODE
            } else {
                local::UNAVAILABLE
            }
            .into());
        };
        p.media_files
            .retain(|(path, _)| part["upload_item_path"] == *path);
        if p.media_files.len() != 1 {
            return Err("附件尚未找到。".into());
        }
        p.avatars.clear();
        p.avatar_files.clear();
        p.voice_processed.clear();
        p.voice_pending.clear();
        p.covered.clear();
        p.wechat_missing.clear();
        p.wechat_attachment_gap = None;
        Ok(())
    }
}
