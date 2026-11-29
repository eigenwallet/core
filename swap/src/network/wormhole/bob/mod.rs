use std::collections::HashSet;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};

use libp2p::request_response;
use libp2p::swarm::{
    ConnectionDenied, ConnectionId, FromSwarm, NetworkBehaviour, THandler, THandlerInEvent,
    THandlerOutEvent, ToSwarm,
};
use libp2p::{Multiaddr, PeerId};
use libp2p_tor::DialPriorityTracker;
use swap_p2p::protocols::wormhole as proto;

mod lazy_store;

use super::WormholeStore;
use lazy_store::LazyWormholeStore;

#[derive(Clone, Debug, Default)]
pub(crate) struct SwapPartners(Arc<Mutex<HashSet<PeerId>>>);

impl SwapPartners {
    pub(crate) fn insert(&self, peer: PeerId) {
        self.0
            .lock()
            .expect("swap partners lock poisoned")
            .insert(peer);
    }

    fn contains(&self, peer: &PeerId) -> bool {
        self.0
            .lock()
            .expect("swap partners lock poisoned")
            .contains(peer)
    }
}

pub struct Behaviour {
    pub(crate) swap_partners: SwapPartners,
    inner: proto::InnerBehaviour,
    store: LazyWormholeStore,
    tor_priority_tracker: Option<DialPriorityTracker>,
}

impl Behaviour {
    pub fn new(
        db: Arc<dyn WormholeStore + Send + Sync>,
        tor_priority_tracker: Option<DialPriorityTracker>,
    ) -> Self {
        Self {
            swap_partners: SwapPartners::default(),
            inner: proto::bob(),
            store: LazyWormholeStore::new(db),
            tor_priority_tracker,
        }
    }
}

impl NetworkBehaviour for Behaviour {
    type ConnectionHandler = <proto::InnerBehaviour as NetworkBehaviour>::ConnectionHandler;
    type ToSwarm = void::Void;

    fn handle_established_inbound_connection(
        &mut self,
        connection_id: ConnectionId,
        peer_id: PeerId,
        local_addr: &Multiaddr,
        remote_addr: &Multiaddr,
    ) -> Result<THandler<Self>, ConnectionDenied> {
        self.inner.handle_established_inbound_connection(
            connection_id,
            peer_id,
            local_addr,
            remote_addr,
        )
    }

    fn handle_established_outbound_connection(
        &mut self,
        connection_id: ConnectionId,
        peer_id: PeerId,
        addr: &Multiaddr,
        role_override: libp2p::core::Endpoint,
        port_use: libp2p::core::transport::PortUse,
    ) -> Result<THandler<Self>, ConnectionDenied> {
        self.inner.handle_established_outbound_connection(
            connection_id,
            peer_id,
            addr,
            role_override,
            port_use,
        )
    }

    fn handle_pending_outbound_connection(
        &mut self,
        _connection_id: ConnectionId,
        maybe_peer: Option<PeerId>,
        _addresses: &[Multiaddr],
        _effective_role: libp2p::core::Endpoint,
    ) -> Result<Vec<Multiaddr>, ConnectionDenied> {
        let Some(peer_id) = maybe_peer else {
            return Ok(vec![]);
        };
        if !self.swap_partners.contains(&peer_id) {
            return Ok(vec![]);
        }
        let Some(addr) = self.store.get(&peer_id) else {
            return Ok(vec![]);
        };
        // A wormhole can be expired. The other onion addresses of the maker go first.
        if let Some(tor_priority_tracker) = &self.tor_priority_tracker {
            tor_priority_tracker.mark_address_deferred(addr);
        }
        tracing::debug!(%peer_id, address = %addr, "Contributing wormhole address for dial");
        Ok(vec![addr.clone()])
    }

    fn on_swarm_event(&mut self, event: FromSwarm<'_>) {
        self.inner.on_swarm_event(event);
    }

    fn on_connection_handler_event(
        &mut self,
        peer_id: PeerId,
        connection_id: ConnectionId,
        event: THandlerOutEvent<Self>,
    ) {
        self.inner
            .on_connection_handler_event(peer_id, connection_id, event);
    }

    fn poll(
        &mut self,
        cx: &mut Context<'_>,
    ) -> Poll<ToSwarm<Self::ToSwarm, THandlerInEvent<Self>>> {
        self.store.poll(cx);

        while let Poll::Ready(event) = self.inner.poll(cx) {
            match event {
                ToSwarm::GenerateEvent(event) => {
                    if let request_response::Event::Message {
                        peer,
                        message:
                            request_response::Message::Request {
                                request, channel, ..
                            },
                        ..
                    } = event
                    {
                        tracing::debug!(
                            %peer,
                            address = %request.address,
                            active = request.active,
                            "Received wormhole from peer"
                        );

                        self.store.insert(peer, request.address, request.active);

                        let _ = self.inner.send_response(channel, ());
                    }
                }
                other => {
                    return Poll::Ready(other.map_out(|_| unreachable!()));
                }
            }
        }

        // Drive any new dirty entries from inserts above.
        self.store.poll(cx);

        Poll::Pending
    }
}
