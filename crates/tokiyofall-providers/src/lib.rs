pub mod acp;
pub mod agy;
pub mod compat;
pub mod opencode;
pub mod router;

pub use acp::{
    is_auth_or_unavailable_error, is_model_unavailable_error, is_quota_or_rate_limit_error,
    AcpCapabilities, AcpClient, AcpEvent, AcpMcpServerSpec, AcpPromptBlock, AcpSessionInfo,
};
pub use agy::{parse_agy_quota, probe_agy, run_agy_print_json, AgyProbe, AgyQuotaSummary};
pub use compat::{
    augment_path_env, call_compat_chat, discover_compat_endpoints, load_dotenv_candidates,
    parse_whisper_json, transcribe_wav_file, CompatEndpoint, CompatVendor,
};
pub use opencode::{parse_opencode_models, probe_opencode, OpenCodeProbe, OpenCodeServeClient};
pub use router::{ModelSlot, ProviderRouter, RouterSelection, TaskTier, OPENCODE_DEFAULT_MODEL};
