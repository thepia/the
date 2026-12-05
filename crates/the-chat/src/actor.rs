//! The chat actor (ADR-0007: ractor). The capability the `the chat` command invokes lives here, in
//! the provider daemon, not in the CLI: a request/reply worker (SPEC-0009 `VERB1`, PAT-01) that
//! answers one message at a time. The daemon's socket loop routes each `invoke` onto it with
//! `ractor::call!` and relays the reply back to the hub with its correlation token.

use ractor::{Actor, ActorProcessingErr, ActorRef, RpcReplyPort};

use crate::chat::reply_to;

pub struct ChatActor;

/// Messages the chat actor accepts.
pub enum ChatMsg {
    /// Request/reply: answer one message through the reply port.
    Say(String, RpcReplyPort<String>),
}

impl Actor for ChatActor {
    type Msg = ChatMsg;
    type State = ();
    type Arguments = ();

    async fn pre_start(
        &self,
        _myself: ActorRef<Self::Msg>,
        _args: (),
    ) -> Result<Self::State, ActorProcessingErr> {
        Ok(())
    }

    async fn handle(
        &self,
        _myself: ActorRef<Self::Msg>,
        msg: Self::Msg,
        _state: &mut Self::State,
    ) -> Result<(), ActorProcessingErr> {
        match msg {
            ChatMsg::Say(text, reply) => {
                if !reply.is_closed() {
                    let _ = reply.send(reply_to(&text));
                }
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn actor_answers_through_its_reply_port() {
        let (chat, handle) = Actor::spawn(None, ChatActor, ())
            .await
            .expect("spawn chat actor");
        let reply = ractor::call!(chat, ChatMsg::Say, "ping".to_string()).expect("say");
        assert_eq!(reply, "pong");
        chat.stop(None);
        handle.await.expect("join");
    }
}
