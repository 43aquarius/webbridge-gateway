pub mod attachment;
pub mod client;
pub mod provider;
pub mod sse_parser;
pub mod transport;

pub use attachment::{extract_latest_turn_instruction, plan_prompt_delivery, DeliveryPlan};
pub use client::{CdpSession, CdpTargetInfo};
pub use provider::{ProviderCapabilities, ProviderManifest, ProviderPlugin, ProviderTier};
pub use transport::{CdpTransportOptions, CdpWebTransport};
