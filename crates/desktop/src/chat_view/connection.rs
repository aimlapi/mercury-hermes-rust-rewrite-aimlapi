//! Connection-loss notice and held Send for an open remote chat.

use super::*;

/// Composer strip copy while this chat's machine cannot answer. A saved machine name is shown
/// when the route has one; otherwise the copy stays generic.
fn machine_unreachable(machine: Option<&str>) -> String {
    match machine {
        Some(machine) => crate::tr_format!("{machine} is unreachable", "{machine} 无法连接", "{machine} 無法連線"),
        None => crate::tr_format!("Machine unreachable", "机器无法连接", "機器無法連線"),
    }
}

impl Mercury {
    /// This chat's own machine is offline/unreachable: its painted transcript and draft stay, but
    /// Send and its controls are held until the same machine answers again.
    pub(crate) fn connection_lost(&self) -> bool {
        let Some(connection) = &self.chat.connection else { return false };
        self.chat.offline || matches!(connection.state(), mercury_gateway::client::ConnectionState::Closed | mercury_gateway::client::ConnectionState::Error)
    }
    /// Saved name of this chat's machine, when its route names a saved gateway.
    fn chat_machine_name(&self) -> Option<String> {
        let origin = self.chat.connection.as_ref()?.route.auth_origin()?;
        self.connections.config.registry.gateways.iter()
            .find(|entry| matches!(entry.mode, connections::Mode::Remote | connections::Mode::Cloud)
                && entry.url.trim().trim_end_matches('/') == origin)
            .map(|entry| entry.label.trim().to_owned())
            .filter(|label| !label.is_empty())
    }
    /// Compact strip copy while this chat's machine is unreachable; `None` when it can send.
    pub(crate) fn connection_notice(&self) -> Option<String> {
        self.connection_lost().then(|| machine_unreachable(self.chat_machine_name().as_deref()))
    }
    /// Re-arm the open chat's resume after its machine dropped: one click redials and resumes the
    /// same session. The notice stays until the machine actually answers and sends a snapshot.
    pub(crate) fn retry_chat_connection(&mut self) -> Task<Message> {
        if !self.connection_lost() { return Task::none(); }
        self.refresh_gateway_chat()
    }
}
