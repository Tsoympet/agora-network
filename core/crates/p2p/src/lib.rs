//! Peer-to-peer networking for Agora via **libp2p** only.
//!
//! Provides gossipsub topics, mempool admission, compact-block IBD helpers,
//! and a swarm runtime used by `agora-node`.

mod config;
mod error;
mod fingerprint;
mod getblock;
mod getheaders;
mod ibd;
mod identity;
mod limits;
mod mempool;
mod messages;
mod network;
mod scoring;
mod seeder;
mod topics;
mod typed_compact;

pub use config::NetworkConfig;
pub use error::P2pError;
pub use fingerprint::{
    fingerprint_topic_tag, network_fingerprint, trident_network_fingerprint, PROTOCOL_VERSION,
    STATE_TRANSITION_VERSION, TRIDENT_CONSENSUS_POLICY_VERSION, TRIDENT_NET_FP_DOMAIN,
    TRIDENT_PROTOCOL_VERSION, TRIDENT_STATE_TRANSITION_VERSION, TRIDENT_TX_SIGNING_VERSION,
    TX_SIGNING_VERSION,
};
pub use getblock::{getblock_protocol, GetBlockRequest, GetBlockResponse, GETBLOCK_PROTOCOL};
pub use getheaders::{
    getheaders_protocol, validate_header_chain, GetHeadersRequest, GetHeadersResponse,
    GETHEADERS_PROTOCOL, MAX_HEADERS_PER_RESPONSE, MAX_LOCATOR_HASHES,
};
pub use ibd::{
    drain_orphans_after, reconstruct_compact_block, short_ids_for_block, tx_short_id, FetchReason,
    OrphanEntry, OrphanPool, PendingFetches, ReconstructError,
};
pub use identity::{load_or_generate_identity, save_identity};
pub use libp2p::PeerId;
pub use limits::{connection_limits_behaviour, connection_limits_for_max_peers};
pub use mempool::{
    mempool_persist_path, mempool_wal_path, Mempool, MempoolKv, DEFAULT_MIN_RELAY_FEE,
    DEFAULT_TEMPLATE_TX_LIMIT, TLT_RBF_MAX_REPLACEMENTS, TLT_RBF_MIN_FEE_INCREASE,
};
pub use messages::NetworkMessage;
pub use network::{dial_addr, NetworkEvent, NetworkHandle, NetworkNode};
pub use scoring::{
    agora_peer_score_params, agora_topic_score_params, GossipTuning, APP_SCORE_BAD_PEER,
    APP_SCORE_GOOD_PEER,
};
pub use seeder::{
    fetch_seeder_peers, fetch_seeder_peers_best_effort, merge_bootstrap_peers,
    normalize_seeder_url, register_with_seeder, SeederBook,
};
pub use topics::{
    blocks_topic, transactions_topic, NetworkTopics, TOPIC_BLOCKS, TOPIC_TRANSACTIONS,
    TOPIC_VERSION,
};
pub use typed_compact::{
    reconstruct_typed_compact, CompactLaneItem, TypedCompactBody, TypedCompactLane,
    COMPACT_LANE_CIVIC_PROPOSAL, COMPACT_LANE_CIVIC_VOTE, COMPACT_LANE_DRC_MULTISIGN,
    COMPACT_LANE_GRANT, COMPACT_LANE_HUB, COMPACT_LANE_MISSION, COMPACT_LANE_PASSPORT,
    COMPACT_LANE_TREASURY, COMPACT_LANE_VESTING, TYPED_COMPACT_VERSION,
};
