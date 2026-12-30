//! Pure-Rust, zero-PII anonymous billing backed by Stripe REST API + PostgreSQL.
//!
//! Privacy architecture (Mullvad-style):
//! - Clients hold a 128-bit random account code (`SKYMUX-XXXX-...`) locally.
//! - SkyMux never stores or logs emails, names, IP addresses, or raw account codes.
//! - PostgreSQL stores `SHA-256(normalized_code)`, the plan and expiry, and the Stripe session,
//!   subscription, and payment IDs needed to honour refunds. See `ledger`.
//! - Stripe itself collects the buyer's payment details, and its dashboard links them to the
//!   account hash through Checkout metadata.
//! - Stripe credentials are read for each use and never cached.
//!
//! Selling with a live key requires `DATABASE_URL` and a Stripe webhook secret
//! (`STRIPE_WEBHOOK_SECRET`); checkout stays closed without them. A public Replit deployment also
//! refuses test keys unless `SKYMUX_ALLOW_TEST_PAYMENTS=1`. `SKYMUX_PUBLIC_ORIGIN` fixes the
//! `https://` site that buyers return to.

mod accounts;
mod checkout;
mod code;
#[cfg(test)]
mod fake_stripe;
mod http;
mod ledger;
mod state;
mod stripe_client;
mod sub_lock;
#[cfg(test)]
mod sub_lock_tests;
mod together;
mod webhook;

pub use accounts::{PassDenied, PassLease};
pub use code::{hash_anon_code, is_valid_anon_code_format};
pub use http::{handle_billing_request, is_billing_path};
pub use ledger::AnonAccountRecord;
pub use state::BillingService;
pub use stripe_client::{verify_stripe_signature, StripePlanPrice};
