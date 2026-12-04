//! Secret handling: encrypted credential payloads, API key digests, signed
//! pagination cursors and console sessions.
//!
//! Wire formats are byte-compatible with the TypeScript implementation so a
//! database written by either server can be opened by the other.

mod api_keys;
mod cursor;
mod secret_box;
mod session;

pub use api_keys::{ApiKeyHasher, GeneratedApiKey};
pub use cursor::{CursorCodec, CursorPayload};
pub use secret_box::SecretBox;
pub use session::{SessionClaims, SessionService};
