//! Motor simulado para probar el contrato de backends sin red ni GTK.

use super::{Backend, BackendCapabilities, BackendDescriptor, BackendKind, BackendStatus};
use std::sync::mpsc as std_mpsc;
use std::thread;
use tokio::sync::mpsc as tokio_mpsc;

static MOCK_DESCRIPTOR: BackendDescriptor = BackendDescriptor {
    kind: BackendKind::Mock,
    name: "Mock",
    phase: 0,
    transport: "Canales en memoria",
    risk: "Ninguno",
    status: BackendStatus::Implemented,
    capabilities: BackendCapabilities {
        reactions: true,
        edits: true,
        delete_messages: true,
        delete_chats: true,
        clear_history: true,
        folders: true,
        voice_notes: true,
        stickers: true,
        gifs: true,
        location: true,
        media: true,
        threads: true,
        calls: false,
        video_calls: false,
        max_attachment_bytes: 1024,
        requires_linked_device: false,
    },
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum MockCommand {
    Ping,
    Fail,
    Stop,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum MockEvent {
    Pong,
    Failed,
}

#[derive(Clone, Copy, Default)]
pub(crate) struct MockBackend;

impl Backend for MockBackend {
    type Command = MockCommand;
    type Event = MockEvent;

    fn descriptor(&self) -> &'static BackendDescriptor {
        &MOCK_DESCRIPTOR
    }

    fn spawn(
        &self,
        event_tx: std_mpsc::Sender<Self::Event>,
    ) -> tokio_mpsc::UnboundedSender<Self::Command> {
        let (cmd_tx, mut cmd_rx) = tokio_mpsc::unbounded_channel::<Self::Command>();
        thread::spawn(move || {
            while let Some(cmd) = cmd_rx.blocking_recv() {
                match cmd {
                    MockCommand::Ping => {
                        let _ = event_tx.send(MockEvent::Pong);
                    }
                    MockCommand::Fail => {
                        let _ = event_tx.send(MockEvent::Failed);
                    }
                    MockCommand::Stop => break,
                }
            }
        });
        cmd_tx
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn el_motor_simulado_responde_comandos() {
        let (event_tx, event_rx) = std_mpsc::channel();
        let backend = MockBackend;
        let cmd_tx = backend.spawn(event_tx);

        assert_eq!(backend.descriptor().name, "Mock");
        cmd_tx.send(MockCommand::Ping).unwrap();
        cmd_tx.send(MockCommand::Fail).unwrap();
        cmd_tx.send(MockCommand::Stop).unwrap();

        assert_eq!(event_rx.recv().unwrap(), MockEvent::Pong);
        assert_eq!(event_rx.recv().unwrap(), MockEvent::Failed);
    }
}
