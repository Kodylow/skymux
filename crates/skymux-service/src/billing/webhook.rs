use super::checkout::id_of;
use super::state::BillingService;
use super::stripe_client::{verify_stripe_signature, StripeCredentials};
use anyhow::anyhow;
use serde_json::Value;
use tracing::info;

/// Why a webhook was not accepted. Stripe resends it in both cases.
#[derive(Debug)]
pub(crate) enum WebhookError {
    /// The request is not a genuine, recent Stripe event.
    Rejected(anyhow::Error),
    /// The event is genuine but could not be processed right now.
    Unprocessed(anyhow::Error),
}

impl BillingService {
    pub(crate) async fn handle_stripe_webhook(
        &self,
        raw_body: &[u8],
        sig_header: &str,
    ) -> Result<(), WebhookError> {
        let creds = self
            .stripe
            .credentials()
            .await
            .map_err(WebhookError::Unprocessed)?;
        let secret = creds.webhook_secret.as_deref().ok_or_else(|| {
            WebhookError::Unprocessed(anyhow!("Stripe webhook secret not configured"))
        })?;
        verify_stripe_signature(raw_body, sig_header, secret).map_err(WebhookError::Rejected)?;
        let event: Value = serde_json::from_slice(raw_body)
            .map_err(|_| WebhookError::Rejected(anyhow!("Stripe webhook is not valid JSON")))?;
        self.apply_event(&event, &creds)
            .await
            .map_err(WebhookError::Unprocessed)
    }

    /// Events about anything SkyMux did not sell are accepted and ignored, because the Stripe
    /// account may be shared and an error would make Stripe retry them for days.
    async fn apply_event(&self, event: &Value, creds: &StripeCredentials) -> anyhow::Result<()> {
        let event_type = event.get("type").and_then(Value::as_str).unwrap_or("");
        let Some(object) = event.pointer("/data/object") else {
            return Ok(());
        };
        match event_type {
            // Bank payments complete checkout as unpaid; the second event follows when they clear.
            "checkout.session.completed" | "checkout.session.async_payment_succeeded" => {
                self.apply_checkout_session(object, creds).await?;
            }
            "customer.subscription.created"
            | "customer.subscription.updated"
            | "customer.subscription.deleted"
            | "customer.subscription.paused"
            | "customer.subscription.resumed" => {
                let ours = object.pointer("/metadata/anon_id_hash").is_some();
                if let Some(id) = id_of(Some(object)).filter(|_| ours) {
                    self.sync_subscription(id, creds).await?;
                }
            }
            "charge.refunded" => {
                // `refunded` is only true once the whole amount has been returned.
                if object.get("refunded").and_then(Value::as_bool) != Some(true) {
                    info!("partial refund: the pass stays active");
                } else if let Some(payment) = id_of(object.get("payment_intent")) {
                    self.refund_payment(payment).await?;
                }
            }
            "charge.dispute.created" => {
                if let Some(payment) = id_of(object.get("payment_intent")) {
                    self.refund_payment(payment).await?;
                }
            }
            _ => {}
        }
        Ok(())
    }
}
