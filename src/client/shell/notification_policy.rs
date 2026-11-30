use super::*;

const MAX_QUEUED_NOTIFICATIONS: usize = 8;
const MAX_NOTIFICATION_ACTIVATIONS: usize = 64;
const COMPLETION_EVIDENCE_GRACE: std::time::Duration = std::time::Duration::from_secs(1);
pub(super) const COMPLETION_RECHECK_INTERVAL: std::time::Duration =
    std::time::Duration::from_millis(50);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum NotificationValidation {
    Current,
    AwaitingSnapshot,
    Stale,
}

fn notification_activation_token() -> String {
    use std::hash::{BuildHasher, Hasher};
    static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let count = COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    // RandomState keys come from the OS RNG, so tokens are not guessable across processes.
    let word = |salt: u64| {
        let mut hasher = std::collections::hash_map::RandomState::new().build_hasher();
        hasher.write_u64(count);
        hasher.write_u64(salt);
        hasher.finish()
    };
    format!("{:016x}{:016x}", word(0), word(1))
}

fn notification_duration(kind: SemanticNotificationKind) -> std::time::Duration {
    std::time::Duration::from_secs(match kind {
        SemanticNotificationKind::NeedsAttention => 8,
        SemanticNotificationKind::Finished => 5,
        SemanticNotificationKind::UpdateInstalled => 3,
        SemanticNotificationKind::Custom => 5,
    })
}

impl ClientShellState {
    pub(super) fn retire_endpoint_notifications(&mut self, endpoint_id: &ClientEndpointId) {
        self.pending_notifications
            .retain(|pending| &pending.endpoint_id != endpoint_id);
        self.queued_notifications
            .retain(|queued| &queued.endpoint_id != endpoint_id);
        if self
            .visible_notification
            .as_ref()
            .is_some_and(|visible| &visible.endpoint_id == endpoint_id)
        {
            self.visible_notification = None;
            self.promote_queued_notification(std::time::Instant::now());
        }
    }

    fn queue_visible_notification(
        &mut self,
        mut notification: ClientVisibleNotification,
        now: std::time::Instant,
    ) {
        if self.visible_notification.is_none() {
            notification.deadline = now + notification_duration(notification.event.kind);
            self.visible_notification = Some(notification);
            return;
        }
        if self.queued_notifications.len() == MAX_QUEUED_NOTIFICATIONS {
            self.queued_notifications.pop_front();
        }
        self.queued_notifications.push_back(notification);
    }

    fn promote_queued_notification(&mut self, now: std::time::Instant) -> bool {
        let Some(mut notification) = self.queued_notifications.pop_front() else {
            return false;
        };
        notification.deadline = now + notification_duration(notification.event.kind);
        self.visible_notification = Some(notification);
        true
    }

    pub(super) fn focus_visible_notification(&mut self, outcome: &mut ClientShellInput) {
        let Some(notification) = self.visible_notification.as_ref() else {
            return;
        };
        if notification.event.pane_id.is_some()
            && !self.endpoint_is_online(&notification.endpoint_id)
        {
            let label = self.endpoint_label(&notification.endpoint_id).to_owned();
            self.receive_endpoint_unavailable(format!("{label} is unavailable"));
            outcome.repaint = true;
            return;
        }
        let notification = self
            .visible_notification
            .take()
            .expect("checked visible notification");
        self.promote_queued_notification(std::time::Instant::now());
        outcome.repaint = true;
        let Some(pane_id) = notification.event.pane_id else {
            return;
        };
        if notification.endpoint_id == self.active_endpoint_id {
            self.push_endpoint_method(
                crate::api::schema::Method::PaneFocus(crate::api::schema::PaneTarget { pane_id }),
                outcome,
            );
        } else if self.endpoint_is_online(&notification.endpoint_id) {
            outcome.actions.push(ClientShellAction::ActivateEndpoint {
                endpoint_id: notification.endpoint_id,
                target: Some(ClientEndpointFocusTarget::Pane(pane_id)),
            });
        }
    }

    pub(crate) fn receive_notification(
        &mut self,
        endpoint_id: &ClientEndpointId,
        event: SemanticNotification,
        now: std::time::Instant,
    ) -> (Vec<ClientShellNotificationEffect>, bool) {
        let delay = if event.kind == SemanticNotificationKind::Custom {
            0
        } else {
            self.config.toast_delay_seconds
        };
        let deadline = now
            .checked_add(std::time::Duration::from_secs(delay))
            .unwrap_or(now);
        let cleared_visible = event.pane_id.as_deref().is_some_and(|pane_id| {
            self.visible_notification.as_ref().is_some_and(|visible| {
                visible.endpoint_id == *endpoint_id
                    && visible.event.pane_id.as_deref() == Some(pane_id)
            })
        });
        if let Some(pane_id) = event.pane_id.as_deref() {
            self.pending_notifications.retain(|pending| {
                pending.endpoint_id != *endpoint_id
                    || pending.event.pane_id.as_deref() != Some(pane_id)
            });
            self.queued_notifications.retain(|queued| {
                queued.endpoint_id != *endpoint_id
                    || queued.event.pane_id.as_deref() != Some(pane_id)
            });
            if cleared_visible {
                self.visible_notification = None;
                self.promote_queued_notification(now);
            }
        }
        // Completion evidence is advisory. A Finished effect is valid only while the
        // client-projected pane remains Done, even when delivery is immediate.
        let validate_state = delay > 0 || event.kind == SemanticNotificationKind::Finished;
        self.pending_notifications.push(ClientPendingNotification {
            endpoint_id: endpoint_id.clone(),
            event,
            deadline,
            expires_at: now.checked_add(COMPLETION_EVIDENCE_GRACE).unwrap_or(now),
            validate_state,
        });
        let (effects, repaint) = self.tick_notifications(now);
        (effects, repaint || cleared_visible)
    }

    pub(crate) fn tick_notifications(
        &mut self,
        now: std::time::Instant,
    ) -> (Vec<ClientShellNotificationEffect>, bool) {
        let mut repaint = false;
        if self
            .visible_notification
            .as_ref()
            .is_some_and(|visible| now >= visible.deadline)
        {
            self.visible_notification = None;
            self.promote_queued_notification(now);
            repaint = true;
        }
        if self
            .visible_endpoint_notice
            .as_ref()
            .is_some_and(|visible| now >= visible.deadline)
        {
            self.visible_endpoint_notice = None;
            repaint = true;
        }

        let pending = std::mem::take(&mut self.pending_notifications);
        let mut effects = Vec::new();
        for pending in pending {
            if pending.deadline > now {
                self.pending_notifications.push(pending);
                continue;
            }
            if pending.validate_state {
                match self.notification_validation(&pending.endpoint_id, &pending.event) {
                    NotificationValidation::Current => {}
                    NotificationValidation::AwaitingSnapshot if now < pending.expires_at => {
                        let mut pending = pending;
                        pending.deadline = now
                            .checked_add(COMPLETION_RECHECK_INTERVAL)
                            .unwrap_or(now)
                            .min(pending.expires_at);
                        self.pending_notifications.push(pending);
                        continue;
                    }
                    NotificationValidation::AwaitingSnapshot | NotificationValidation::Stale => {
                        continue;
                    }
                }
            }
            let target_active =
                self.notification_target_is_active(&pending.endpoint_id, &pending.event);
            let suppress_external = target_active && self.outer_focused != Some(false);
            // While the target pane is visible and focused, Finished or soundless
            // notifications must not emit local sound or a visual bell.
            let suppress_active_target_alert = (pending.event.kind
                == SemanticNotificationKind::Finished
                || pending.event.sound.is_none())
                && suppress_external;
            if let Some(sound) = pending.event.sound {
                if !suppress_active_target_alert {
                    effects.push(ClientShellNotificationEffect::Sound {
                        sound: match sound {
                            SemanticNotificationSound::Done => crate::sound::Sound::Done,
                            SemanticNotificationSound::Request => crate::sound::Sound::Request,
                        },
                        agent: pending.event.agent.clone(),
                    });
                }
            }
            if self.config.visual_bell_enabled
                && !suppress_active_target_alert
                && self.trigger_visual_bell(now)
            {
                effects.push(ClientShellNotificationEffect::VisualBell);
                repaint = true;
            }

            let show_terminal =
                self.config.toast_delivery.includes_terminal() && !suppress_external;
            // Terminals drop their own toast while focused, which would leave only the
            // sound for a pane the user is not looking at.
            let terminal_toast_unseen = show_terminal
                && self.config.toast_delivery.includes_herdr_fallback()
                && !target_active
                && self.terminal_toast_hidden_while_focused
                && self.outer_focused != Some(false);
            let show_herdr = (self.config.toast_delivery.includes_herdr()
                && (!target_active || pending.event.kind == SemanticNotificationKind::Custom))
                || terminal_toast_unseen;
            let show_system = self.config.toast_delivery.includes_system() && !suppress_external;

            let notification_target = (show_terminal || show_system)
                .then(|| {
                    pending.event.pane_id.as_ref().and_then(|pane_id| {
                        self.endpoint_boot_id(&pending.endpoint_id).map(|boot_id| {
                            ClientSystemNotificationTarget {
                                endpoint_id: pending.endpoint_id.clone(),
                                boot_id: boot_id.to_owned(),
                                pane_id: pane_id.clone(),
                            }
                        })
                    })
                })
                .flatten();
            #[cfg(windows)]
            let system_target = notification_target.clone().filter(|_| show_system);

            if show_herdr {
                self.queue_visible_notification(
                    ClientVisibleNotification {
                        endpoint_id: pending.endpoint_id.clone(),
                        event: pending.event.clone(),
                        deadline: now,
                    },
                    now,
                );
                repaint = true;
            }

            if show_terminal {
                let activation = notification_target
                    .clone()
                    .map(|target| self.register_notification_activation(target));
                effects.push(ClientShellNotificationEffect::Terminal {
                    title: pending.event.title.clone(),
                    body: pending.event.body.clone(),
                    activation,
                });
            }
            if show_system {
                effects.push(ClientShellNotificationEffect::System {
                    title: pending.event.title,
                    body: pending.event.body,
                    #[cfg(windows)]
                    target: system_target,
                });
            }
        }
        (effects, repaint)
    }

    pub(crate) fn notification_target_is_current(
        &self,
        endpoint_id: &ClientEndpointId,
        target: &ClientEndpointFocusTarget,
    ) -> bool {
        let ClientEndpointFocusTarget::Notification { pane_id, boot_id } = target else {
            return true;
        };
        self.endpoint_is_online(endpoint_id)
            && self
                .endpoints
                .iter()
                .find(|endpoint| &endpoint.endpoint_id == endpoint_id)
                .and_then(|endpoint| endpoint.snapshot.as_deref())
                .is_some_and(|snapshot| {
                    snapshot.boot_id == *boot_id
                        && snapshot.panes.iter().any(|pane| pane.pane_id == *pane_id)
                })
    }

    fn register_notification_activation(
        &mut self,
        target: ClientSystemNotificationTarget,
    ) -> ClientNotificationActivation {
        if self.notification_activations.len() == MAX_NOTIFICATION_ACTIVATIONS {
            self.notification_activations.pop_front();
        }
        let activation = ClientNotificationActivation {
            token: notification_activation_token(),
            target,
        };
        self.notification_activations.push_back(activation.clone());
        activation
    }

    /// Resolves a token that a notification channel handed back after a click.
    pub(crate) fn activate_notification_token(&mut self, token: &str) -> ClientShellInput {
        let Some(index) = self
            .notification_activations
            .iter()
            .position(|activation| activation.token == token)
        else {
            return ClientShellInput::default();
        };
        let Some(activation) = self.notification_activations.remove(index) else {
            return ClientShellInput::default();
        };
        self.activate_system_notification(activation.target)
    }

    pub(crate) fn set_terminal_toast_hidden_while_focused(&mut self, hidden: bool) {
        self.terminal_toast_hidden_while_focused = hidden;
    }

    /// Channels that cannot report a click (a terminal's own OSC 9 toast, a Rootshell
    /// push) only bring the terminal back. When one is shown while herdr is out of
    /// focus, the pane that raised the latest one is focused on the next focus gain.
    pub(crate) fn arm_focus_activations(&mut self, tokens: Vec<String>) {
        let Some(token) = tokens.last() else {
            return;
        };
        if self.outer_focused != Some(false) {
            return;
        }
        if let Some(activation) = self
            .notification_activations
            .iter()
            .find(|activation| &activation.token == token)
        {
            self.focus_armed_activation = Some(activation.target.clone());
        }
    }

    pub(crate) fn activate_system_notification(
        &mut self,
        target: ClientSystemNotificationTarget,
    ) -> ClientShellInput {
        let focus = ClientEndpointFocusTarget::Notification {
            pane_id: target.pane_id,
            boot_id: target.boot_id,
        };
        let mut outcome = ClientShellInput::default();
        if self.notification_target_is_current(&target.endpoint_id, &focus) {
            outcome.actions.push(ClientShellAction::ActivateEndpoint {
                endpoint_id: target.endpoint_id,
                target: Some(focus),
            });
        }
        outcome
    }

    fn notification_target_is_active(
        &self,
        endpoint_id: &ClientEndpointId,
        event: &SemanticNotification,
    ) -> bool {
        if endpoint_id != &self.active_endpoint_id {
            return false;
        }
        let Some(snapshot) = self
            .endpoints
            .iter()
            .find(|endpoint| &endpoint.endpoint_id == endpoint_id)
            .and_then(|endpoint| endpoint.snapshot.as_deref())
        else {
            return false;
        };
        if let Some(tab_id) = event.tab_id.as_deref() {
            return snapshot.focused_tab_id.as_deref() == Some(tab_id);
        }
        event.workspace_id.as_deref().is_some_and(|workspace_id| {
            snapshot.focused_workspace_id.as_deref() == Some(workspace_id)
        })
    }

    fn notification_validation(
        &self,
        endpoint_id: &ClientEndpointId,
        event: &SemanticNotification,
    ) -> NotificationValidation {
        let Some(pane_id) = event.pane_id.as_deref() else {
            // Finished notifications carry no independently trustworthy completion state. Without
            // a projected pane to verify as Done, do not emit completion chrome or sound.
            return if event.kind == SemanticNotificationKind::Finished {
                NotificationValidation::Stale
            } else {
                NotificationValidation::Current
            };
        };
        let Some(agent) = self
            .endpoints
            .iter()
            .find(|endpoint| &endpoint.endpoint_id == endpoint_id)
            .and_then(|endpoint| endpoint.snapshot.as_deref())
            .and_then(|snapshot| {
                snapshot
                    .agents
                    .iter()
                    .find(|agent| agent.pane_id == pane_id)
            })
        else {
            return NotificationValidation::AwaitingSnapshot;
        };
        match event.kind {
            SemanticNotificationKind::NeedsAttention
                if agent.agent_status == crate::api::schema::AgentStatus::Blocked =>
            {
                NotificationValidation::Current
            }
            SemanticNotificationKind::Finished
                if agent.agent_status == crate::api::schema::AgentStatus::Done =>
            {
                NotificationValidation::Current
            }
            SemanticNotificationKind::Finished
                if agent.agent_status == crate::api::schema::AgentStatus::Working =>
            {
                NotificationValidation::AwaitingSnapshot
            }
            SemanticNotificationKind::UpdateInstalled | SemanticNotificationKind::Custom => {
                NotificationValidation::Current
            }
            SemanticNotificationKind::NeedsAttention | SemanticNotificationKind::Finished => {
                NotificationValidation::Stale
            }
        }
    }
}
