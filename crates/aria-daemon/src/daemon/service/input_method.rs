use std::pin::Pin;

use tokio::sync::{mpsc, watch};
use tokio_stream::{Stream, StreamExt, wrappers::ReceiverStream};
use tokio_util::sync::CancellationToken;
use tonic::{Request, Response, Status, Streaming};

use aria_platform::delivery::{InputMethod, InputMethodAttachment};
use aria_platform::hotkey::HotkeyState;
use aria_settings::rpc::RpcErrorCode;

use crate::ipc::protocol::composition_outcome;
use crate::ipc::wire;

const METHOD: &str = "InputMethodService/Attach";

const OUT_CAPACITY: usize = 8;

#[derive(Debug, thiserror::Error)]
enum InputMethodError {
    #[error("the daemon is stopping")]
    ShuttingDown,
}

impl From<&InputMethodError> for RpcErrorCode {
    fn from(error: &InputMethodError) -> Self {
        match error {
            InputMethodError::ShuttingDown => Self::ShuttingDown,
        }
    }
}

/// Served on the unix socket only.
pub(in crate::daemon) struct InputMethodRpc {
    input_method: InputMethod,
    hotkey: watch::Receiver<Option<HotkeyState>>,
    /// The daemon's stop, so an open stream doesn't hold the drain open.
    shutdown: CancellationToken,
}

impl InputMethodRpc {
    pub(in crate::daemon) fn new(
        input_method: InputMethod,
        hotkey: watch::Receiver<Option<HotkeyState>>,
        shutdown: CancellationToken,
    ) -> Self {
        Self {
            input_method,
            hotkey,
            shutdown,
        }
    }
}

type CommandStream =
    Pin<Box<dyn Stream<Item = Result<wire::AttachInputMethodResponse, Status>> + Send>>;

#[tonic::async_trait]
impl wire::input_method_service_server::InputMethodService for InputMethodRpc {
    type AttachStream = CommandStream;

    async fn attach(
        &self,
        request: Request<Streaming<wire::AttachInputMethodRequest>>,
    ) -> Result<Response<Self::AttachStream>, Status> {
        let attachment = self.input_method.attach();
        let hotkey = self.hotkey.clone();
        let shutdown = self.shutdown.clone();
        let answers = request.into_inner();
        let (out, commands) = mpsc::channel(OUT_CAPACITY);
        tokio::spawn(async move {
            tokio::select! {
                biased;
                () = shutdown.cancelled() => {
                    let status = super::failed(METHOD, &InputMethodError::ShuttingDown);
                    // The input method may already be gone.
                    let _ = out.send(Err(status)).await;
                }
                () = serve(attachment, answers, hotkey, &out) => super::served(METHOD),
            }
        });
        Ok(Response::new(Box::pin(ReceiverStream::new(commands))))
    }
}

async fn serve<S>(
    mut attachment: InputMethodAttachment,
    mut answers: S,
    mut hotkey: watch::Receiver<Option<HotkeyState>>,
    out: &mpsc::Sender<Result<wire::AttachInputMethodResponse, Status>>,
) where
    S: Stream<Item = Result<wire::AttachInputMethodRequest, Status>> + Unpin,
{
    let armed = |state: &Option<HotkeyState>| *state == Some(HotkeyState::Armed);
    attachment.set_holds_keys(armed(&hotkey.borrow_and_update()));
    loop {
        tokio::select! {
            () = out.closed() => return,
            // Without a hotkey the state never changes and keys are never held.
            Ok(()) = hotkey.changed() => {
                attachment.set_holds_keys(armed(&hotkey.borrow_and_update()));
            }
            command = attachment.next() => {
                let Some(command) = command else { return };
                if out.send(Ok(command.into())).await.is_err() {
                    return;
                }
            }
            answer = answers.next() => {
                let Some(Ok(answer)) = answer else { return };
                attachment.answer(answer.command_id, composition_outcome(&answer));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::time::Duration;

    use tokio_stream::wrappers::UnboundedReceiverStream;

    #[tokio::test]
    async fn an_input_method_that_leaves_frees_its_place() {
        let input_method = InputMethod::default();
        let (_state, hotkey) = watch::channel(Some(HotkeyState::Armed));
        let (answers, stream) = mpsc::unbounded_channel();
        let (out, mut commands) = mpsc::channel(OUT_CAPACITY);
        let serving = tokio::spawn({
            let attachment = input_method.attach();
            async move {
                serve(
                    attachment,
                    UnboundedReceiverStream::new(stream),
                    hotkey,
                    &out,
                )
                .await;
            }
        });

        // A newer build's message, or a late answer, ends nothing.
        answers
            .send(Ok(wire::AttachInputMethodRequest {
                command_id: 99,
                outcome: 42,
            }))
            .unwrap();
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert!(!serving.is_finished());

        drop(answers);
        serving.await.unwrap();
        assert!(commands.recv().await.is_none());
    }

    #[tokio::test]
    async fn a_newer_input_method_ends_the_earlier_stream() {
        let input_method = InputMethod::default();
        let (_state, hotkey) = watch::channel(None);
        let (_answers, stream) = mpsc::unbounded_channel();
        let (out, _commands) = mpsc::channel(OUT_CAPACITY);
        let first = input_method.attach();
        let _second = input_method.attach();

        tokio::time::timeout(
            Duration::from_secs(2),
            serve(first, UnboundedReceiverStream::new(stream), hotkey, &out),
        )
        .await
        .expect("the earlier stream should end");
    }
}
