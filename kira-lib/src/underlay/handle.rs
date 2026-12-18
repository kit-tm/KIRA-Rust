//! Interacting with an [UnderlayObserverConnection].
//!
//! The main struct is the [UnderlayObserverHandle].

use derive_more::derive::{
    Display,
    Error,
    From,
};
use futures::{
    SinkExt,
    channel::{
        mpsc::UnboundedSender,
        oneshot,
    },
};
use kira_forwarding::underlay::{
    UnderlayInformationProvider,
    UnderlayNeighborInformation,
};

// docs
#[allow(unused_imports)]
use super::*;
use crate::{
    domain::underlay::{
        InterfaceId,
        UnderlayNeighbor,
        UnderlayNeighborId,
    },
    underlay::information_base::UnderlayNeighborInterfaceDownError,
};

/// Sender used by the [UnderlayObserverHandle]
/// to send request to the [UnderlayObserverConnection].
type UnderlayObserverHandleTx = UnboundedSender<UnderlayObserverHandleRequest>;

/// Handle to inspect an [UnderlayInformationBase].
///
/// The [UnderlayInformationBase] is managed by the [UnderlayObserverConnection].
/// This struct is created using the [observe_underlay] function.
///
/// [UnderlayInformationBase]: super::information_base::UnderlayInformationBase
#[derive(Debug, Clone)]
pub struct UnderlayObserverHandle {
    tx: UnderlayObserverHandleTx,
}

#[derive(Debug)]
/// Requests relayed by the [UnderlayObserverHandle] to the
pub(super) enum UnderlayObserverHandleRequest {
    GetInformation {
        ulnid: UnderlayNeighborId,
        response: oneshot::Sender<Option<UnderlayNeighborInformation>>,
    },
    RegisterUnderlayNeighbor {
        neighbor: UnderlayNeighbor,
        response: oneshot::Sender<Result<UnderlayNeighborId, UnderlayNeighborInterfaceDownError>>,
    },
    UnregisterUnderlayNeighbor {
        ulnid: UnderlayNeighborId,
        // no response because UnderlayNeighborUpdate is "response"
    },
    GetAvailable {
        response: oneshot::Sender<Vec<InterfaceId>>,
    },
}

#[derive(Debug, Display, Error, From)]
/// Error on [UnderlayObserverHandle] failure.
pub enum UnderlayObserverHandleError {
    /// An interface is down.
    InterfaceDown(UnderlayNeighborInterfaceDownError),
    /// The [UnderlayObserverConnection] stopped.
    Stopped(UnderlayObserverStoppedError),
}

#[derive(Debug, Display, Error)]
#[display("The underlay observer stopped")]
/// The [UnderlayObserverConnection] stopped, so it can't answer requests anymore.
///
/// It stops once nobody receives its [UnderlayNeighborUpdates](UnderlayNeighborUpdate) or its
/// task is dropped. A request it received before but didn't answer yet fails the same way.
///
/// See [observe_underlay] on an example on how to use the handle properly.
pub struct UnderlayObserverStoppedError;

impl UnderlayObserverHandle {
    pub(super) fn new(handle_tx: UnderlayObserverHandleTx) -> Self {
        Self { tx: handle_tx }
    }

    /// Sends `request` to the [UnderlayObserverConnection].
    async fn send(
        &mut self,
        request: UnderlayObserverHandleRequest,
    ) -> Result<(), UnderlayObserverStoppedError> {
        self.tx
            .send(request)
            .await
            .map_err(|_| UnderlayObserverStoppedError)
    }

    /// Sends the request built by `request` and waits for its response.
    ///
    /// The [UnderlayObserverConnection] drops the response sender without an answer if it
    /// stops, e.g. as its task is cancelled while handling the request.
    async fn request<T>(
        &mut self,
        request: impl FnOnce(oneshot::Sender<T>) -> UnderlayObserverHandleRequest,
    ) -> Result<T, UnderlayObserverStoppedError> {
        let (response, answer) = oneshot::channel();
        self.send(request(response)).await?;
        answer.await.map_err(|_| UnderlayObserverStoppedError)
    }

    /// Get [UnderlayNeighborInformation] of an [UnderlayNeighborId].
    ///
    /// If no underlay neighbor is known under this id [None] is returned.
    pub async fn get_information(
        &mut self,
        ulnid: &UnderlayNeighborId,
    ) -> Result<Option<UnderlayNeighborInformation>, UnderlayObserverStoppedError> {
        log::trace!(target: "underlay_observer::handle", "get_information {ulnid:?}");
        let ulnid = *ulnid;
        self.request(|response| UnderlayObserverHandleRequest::GetInformation { ulnid, response })
            .await
    }

    /// Register a new [UnderlayNeighbor].
    ///
    /// Returns [UnderlayObserverHandleError::InterfaceDown] if the neighbor's interface is currently down.
    pub async fn register_neighbor(
        &mut self,
        neighbor: UnderlayNeighbor,
    ) -> Result<UnderlayNeighborId, UnderlayObserverHandleError> {
        log::trace!(target: "underlay_observer::handle", "register_neighbor {}%{}", neighbor.ll_ipv6(), neighbor.interface_id());
        let registered = self
            .request(
                |response| UnderlayObserverHandleRequest::RegisterUnderlayNeighbor {
                    neighbor,
                    response,
                },
            )
            .await?;
        Ok(registered?)
    }

    /// Unregister a [UnderlayNeighbor].
    ///
    /// This function returns nothing on success.
    /// If you want to know *if* an [UnderlayNeighbor] existed listen to the generated
    /// [UnderlayNeighborUpdate::UnderlayNeighborDown] event on
    /// the [UnderlayNeighborUpdatesRx].
    pub async fn unregister_neighbor(
        &mut self,
        ulnid: &UnderlayNeighborId,
    ) -> Result<(), UnderlayObserverStoppedError> {
        log::trace!(target: "underlay_observer::handle", "unregister_neighbor {ulnid}");
        self.send(UnderlayObserverHandleRequest::UnregisterUnderlayNeighbor { ulnid: *ulnid })
            .await
    }

    /// Get the [InterfaceIds](InterfaceId) of all interfaces that are up.
    pub async fn get_available(
        &mut self,
    ) -> Result<Vec<InterfaceId>, UnderlayObserverStoppedError> {
        log::trace!(target: "underlay_observer::handle", "get_available");
        self.request(|response| UnderlayObserverHandleRequest::GetAvailable { response })
            .await
    }
}

#[derive(Debug, Display, Error)]
/// Error for the implementation of the [UnderlayInformationProvider] trait
/// for the [UnderlayObserverHandle].
pub enum ProvidingInfoError {
    /// The [UnderlayObserverConnection] stopped.
    UnderlayObserverStopped(UnderlayObserverStoppedError),
}

impl UnderlayInformationProvider for UnderlayObserverHandle {
    type Error = ProvidingInfoError;
    type Information = UnderlayNeighborInformation;

    async fn get_information(
        &mut self,
        ulnid: &UnderlayNeighborId,
    ) -> Result<Option<Self::Information>, Self::Error> {
        match UnderlayObserverHandle::get_information(self, ulnid).await {
            Err(e) => Err(ProvidingInfoError::UnderlayObserverStopped(e)),
            Ok(info) => Ok(info),
        }
    }
}

#[cfg(test)]
mod tests {
    use futures::{
        StreamExt,
        channel::mpsc::unbounded,
    };

    use super::*;

    #[tokio::test]
    async fn a_dropped_response_is_an_error() {
        let (tx, mut requests) = unbounded();
        let mut handle = UnderlayObserverHandle::new(tx);
        // the connection stops while handling the request
        let connection = tokio::spawn(async move { drop(requests.next().await) });
        assert!(handle.get_available().await.is_err());
        connection.await.unwrap();
    }

    #[tokio::test]
    async fn a_closed_connection_is_an_error() {
        let (tx, requests) = unbounded();
        drop(requests);
        let mut handle = UnderlayObserverHandle::new(tx);
        assert!(handle.get_available().await.is_err());
    }
}
