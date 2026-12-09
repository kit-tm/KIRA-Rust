//! In-process access to the distributed hash table (DHT) of KIRA.
//!
//! The [DhtClient] injects store and fetch requests into the running
//! [R²/KAD](kira_r2kad::R2Kad) instance and waits for their results.
//! It is used by the REST API as well as by internal services like the
//! [DNS resolver](crate::dns).

use std::time::Duration;

use derive_more::{
    Display,
    Error,
};
use kira_r2kad::{
    domain::{
        NodeId,
        ProtocolMessage,
        protocol_event::DebugEvent,
        protocol_message::dht::{
            FetchErr,
            LHTInput,
            LHTOutput,
            StoreOk,
        },
    },
    use_cases::{
        FetchInjectData,
        InjectionMessageData,
        StoreInjectData,
        inject_messages::InjectionResult,
    },
};
use tokio::{
    sync::mpsc,
    time::timeout,
};

/// Errors of a [DhtClient] request.
#[derive(Debug, Display, Error, Clone, Copy, PartialEq, Eq)]
pub enum DhtError {
    /// The request could not be handed to R²/KAD, e.g., because KIRA stopped.
    #[display("Error sending request.")]
    SendError,
    /// The node has no contacts the request could be sent to.
    #[display("Node is isolated.")]
    Isolated,
    /// R²/KAD dropped the request without a result.
    #[display("Receive Error.")]
    ReceiveError,
    /// No result was received within the timeout of the [DhtClient] request.
    #[display("Timeout of request.")]
    Timeout,
    /// R²/KAD did not receive a response in time.
    #[display("Timeout of request (RPC).")]
    RpcTimeout,
    /// The response does not match the request.
    #[display("Response message received isn't expected type.")]
    MessageReceiveMismatch,
    /// No value is stored under the key.
    #[display("Unable to locate resource in the network.")]
    NotFound,
    /// Storing the value failed.
    #[display("Storing the value failed.")]
    StoreFailed,
}

/// Handle to inject DHT requests into a running [Kira](crate::Kira) instance.
///
/// Obtain it with [Kira::dht_client](crate::Kira::dht_client).
#[derive(Debug, Clone)]
pub struct DhtClient {
    tx: mpsc::Sender<DebugEvent>,
}

impl DhtClient {
    /// Creates a client that sends its requests to the debug input channel of R²/KAD.
    pub fn new(tx: mpsc::Sender<DebugEvent>) -> Self {
        Self { tx }
    }

    /// Stores `value` under `key` in the DHT.
    ///
    /// With `restore`, the node periodically stores the value again so that
    /// it doesn't expire.
    pub async fn store(
        &self,
        key: NodeId,
        value: LHTInput,
        restore: bool,
        wait: Duration,
    ) -> Result<StoreOk, DhtError> {
        let (tx, rx) = mpsc::unbounded_channel();
        let data = StoreInjectData {
            handle: key,
            data: value,
            restore,
        };
        let event = DebugEvent::InjectMessage(None, InjectionMessageData::Store(data, tx));
        match self.request(event, rx, wait).await? {
            InjectionResult::Answered(msg) => match *msg {
                ProtocolMessage::StoreRsp(rsp) => rsp.data.status.map_err(|e| {
                    log::debug!(target: "dht_client", "Storing key {key} failed: {e:?}");
                    DhtError::StoreFailed
                }),
                _ => Err(DhtError::MessageReceiveMismatch),
            },
            InjectionResult::Isolated => Err(DhtError::Isolated),
            InjectionResult::Timeout => Err(DhtError::RpcTimeout),
        }
    }

    /// Fetches all values stored under `key` in the DHT.
    pub async fn fetch(&self, key: NodeId, wait: Duration) -> Result<LHTOutput, DhtError> {
        let (tx, rx) = mpsc::unbounded_channel();
        let data = FetchInjectData { handle: key };
        let event = DebugEvent::InjectMessage(None, InjectionMessageData::Fetch(data, tx));
        match self.request(event, rx, wait).await? {
            InjectionResult::Answered(msg) => match *msg {
                ProtocolMessage::FetchRsp(rsp) => rsp.data.data.map_err(|e| match e {
                    FetchErr::NotFoundErr => DhtError::NotFound,
                }),
                _ => Err(DhtError::MessageReceiveMismatch),
            },
            InjectionResult::Isolated => Err(DhtError::Isolated),
            InjectionResult::Timeout => Err(DhtError::Timeout),
        }
    }

    async fn request(
        &self,
        event: DebugEvent,
        mut rx: mpsc::UnboundedReceiver<InjectionResult>,
        wait: Duration,
    ) -> Result<InjectionResult, DhtError> {
        // the time to queue the request counts towards the timeout
        let result = timeout(wait, async {
            self.tx.send(event).await.map_err(|_| DhtError::SendError)?;
            rx.recv().await.ok_or(DhtError::ReceiveError)
        })
        .await
        .map_err(|_| DhtError::Timeout)??;
        log::trace!(target: "dht_client", "Received injection result [{result:?}]");
        Ok(result)
    }
}
