use axum::{
    body::Bytes,
    extract::State,
    http::{HeaderMap, StatusCode},
    response::IntoResponse,
};
use chrono::{DateTime, NaiveDateTime, Utc};
use sea_orm::{ActiveModelTrait, ColumnTrait, EntityTrait, QueryFilter, Set, TransactionTrait};
use stripe::{Event, EventObject, EventType, Webhook};
use uuid::Uuid;

use crate::{
    app::App,
    billing::{
        cache::update_user_subscription_cache,
        models::{stripe_subscription, subscription_status::SubscriptionStatus},
    },
    database::models::user,
};

pub async fn webhooks<ExtraConfig: Clone + Send + Sync + 'static>(
    State(app): State<App<ExtraConfig>>,
    headers: HeaderMap,
    body: Bytes,
) -> impl IntoResponse {
    let stripe_config = match &app.config.stripe {
        Some(c) => c.clone(),
        None => return StatusCode::SERVICE_UNAVAILABLE.into_response(),
    };

    let sig = match headers
        .get("stripe-signature")
        .and_then(|v| v.to_str().ok())
    {
        Some(s) => s.to_owned(),
        None => return StatusCode::BAD_REQUEST.into_response(),
    };

    let payload = match std::str::from_utf8(&body) {
        Ok(s) => s,
        Err(_) => return StatusCode::BAD_REQUEST.into_response(),
    };

    let event = match Webhook::construct_event(payload, &sig, &stripe_config.webhook_secret) {
        Ok(e) => e,
        Err(e) => {
            tracing::warn!("Stripe webhook signature validation failed: {}", e);
            return StatusCode::BAD_REQUEST.into_response();
        }
    };

    if let Err(e) = handle_event(&app, event).await {
        tracing::error!("Error handling Stripe webhook: {}", e);
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    }

    StatusCode::OK.into_response()
}

async fn handle_event<ExtraConfig: Clone + Send + Sync + 'static>(
    app: &App<ExtraConfig>,
    event: Event,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    match event.type_ {
        EventType::CheckoutSessionCompleted => {
            if let EventObject::CheckoutSession(session) = event.data.object {
                handle_checkout_completed(app, session).await?;
            }
        }
        EventType::CustomerSubscriptionUpdated => {
            if let EventObject::Subscription(subscription) = event.data.object {
                handle_subscription_updated(app, subscription).await?;
            }
        }
        EventType::CustomerSubscriptionDeleted => {
            if let EventObject::Subscription(subscription) = event.data.object {
                handle_subscription_deleted(app, subscription).await?;
            }
        }
        EventType::InvoicePaymentSucceeded => {
            if let EventObject::Invoice(invoice) = event.data.object {
                handle_payment_succeeded(app, invoice).await?;
            }
        }
        EventType::InvoicePaymentFailed => {
            if let EventObject::Invoice(invoice) = event.data.object {
                handle_payment_failed(app, invoice).await?;
            }
        }
        _ => {}
    }
    Ok(())
}

async fn handle_checkout_completed<ExtraConfig: Clone + Send + Sync + 'static>(
    app: &App<ExtraConfig>,
    session: stripe::CheckoutSession,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let metadata = session.metadata.unwrap_or_default();
    let user_id_str = metadata
        .get("user_id")
        .ok_or("missing user_id in metadata")?;
    let plan = metadata
        .get("plan")
        .ok_or("missing plan in metadata")?
        .clone();
    let user_id = Uuid::parse_str(user_id_str)?;

    let (stripe_subscription_id, expanded_sub) = match &session.subscription {
        Some(stripe::Expandable::Id(id)) => (id.to_string(), None),
        Some(stripe::Expandable::Object(sub)) => (sub.id.to_string(), Some(sub.as_ref().clone())),
        None => return Err("checkout session has no subscription".into()),
    };

    let customer_id = match &session.customer {
        Some(stripe::Expandable::Id(id)) => id.to_string(),
        Some(stripe::Expandable::Object(c)) => c.id.to_string(),
        None => return Err("checkout session has no customer".into()),
    };

    // Populate real period bounds and status from Stripe when available so
    // `current_period_end` is accurate even before `subscription.updated`.
    let fetched_sub = match expanded_sub {
        Some(sub) => Some(sub),
        None => match (
            &app.config.stripe,
            stripe_subscription_id.parse::<stripe::SubscriptionId>(),
        ) {
            (Some(cfg), Ok(sub_id)) => {
                let client = stripe::Client::new(&cfg.secret_key);
                stripe::Subscription::retrieve(&client, &sub_id, &[])
                    .await
                    .ok()
            }
            _ => None,
        },
    };

    let now = Utc::now().naive_utc();
    let (status, period_start, period_end, cancel_at_period_end) = match &fetched_sub {
        Some(sub) => (
            stripe_status_to_ours(&sub.status),
            timestamp_to_naive(sub.current_period_start),
            timestamp_to_naive(sub.current_period_end),
            sub.cancel_at_period_end,
        ),
        None => {
            // If Stripe could not be queried, never assume paid access unless
            // the checkout session itself reports Paid or NoPaymentRequired.
            let fallback_status = match session.payment_status {
                stripe::CheckoutSessionPaymentStatus::Paid
                | stripe::CheckoutSessionPaymentStatus::NoPaymentRequired => {
                    SubscriptionStatus::Active
                }
                stripe::CheckoutSessionPaymentStatus::Unpaid => SubscriptionStatus::PastDue,
            };
            (fallback_status, now, now, false)
        }
    };

    let txn = app.db.begin().await?;

    // Idempotent on Stripe webhook retries: if this subscription was already
    // recorded, ensure the user cache reflects its status and return 200.
    let existing = stripe_subscription::Entity::find()
        .filter(stripe_subscription::Column::StripeSubscriptionId.eq(&stripe_subscription_id))
        .one(&txn)
        .await?;

    let (sub_id, effective_status, newly_activated) = if let Some(existing) = existing {
        (existing.id, existing.status, false)
    } else {
        let row = stripe_subscription::ActiveModel {
            user_id: Set(user_id),
            stripe_customer_id: Set(customer_id),
            stripe_subscription_id: Set(stripe_subscription_id),
            plan: Set(plan.clone()),
            status: Set(status.clone()),
            current_period_start: Set(period_start),
            current_period_end: Set(period_end),
            cancel_at_period_end: Set(cancel_at_period_end),
            created_at: Set(now),
            updated_at: Set(now),
            ..Default::default()
        };
        let inserted = row.insert(&txn).await?;
        (inserted.id, status, true)
    };

    if effective_status == SubscriptionStatus::Active {
        update_user_subscription_cache(
            &txn,
            user_id,
            Some(sub_id),
            Some("stripe".to_string()),
            Some(plan),
        )
        .await?;
    }

    txn.commit().await?;

    if newly_activated && effective_status == SubscriptionStatus::Active {
        crate::metrics::business::record_subscription_activated();
    }

    Ok(())
}

async fn handle_subscription_updated<ExtraConfig: Clone + Send + Sync + 'static>(
    app: &App<ExtraConfig>,
    subscription: stripe::Subscription,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let stripe_sub_id = subscription.id.to_string();
    let txn = app.db.begin().await?;

    let existing = stripe_subscription::Entity::find()
        .filter(stripe_subscription::Column::StripeSubscriptionId.eq(&stripe_sub_id))
        .one(&txn)
        .await?;

    let Some(existing) = existing else {
        // Return an error (500) so Stripe retries after `checkout.session.completed`
        // creates the subscription row, rather than silently dropping out-of-order events.
        return Err(format!("subscription {stripe_sub_id} not yet created; retry later").into());
    };

    // In Stripe, `canceled` (and `incomplete_expired`) are terminal states for
    // a subscription ID — a delayed or retried `subscription.updated` snapshot
    // must never resurrect a canceled subscription or restore paid access.
    if existing.status == SubscriptionStatus::Canceled {
        txn.commit().await?;
        return Ok(());
    }

    // `incomplete` is strictly an initial pre-payment Stripe state: once a
    // subscription is already `Active`, a delayed/retried `incomplete` event
    // from checkout creation must never downgrade it.
    if subscription.status == stripe::SubscriptionStatus::Incomplete
        && existing.status == SubscriptionStatus::Active
    {
        txn.commit().await?;
        return Ok(());
    }

    let previous_status = existing.status.clone();
    let status = stripe_status_to_ours(&subscription.status);
    let period_start = timestamp_to_naive(subscription.current_period_start);
    let period_end = timestamp_to_naive(subscription.current_period_end);
    let cancel_at_period_end = subscription.cancel_at_period_end;

    // Ignore out-of-order replays from an earlier billing period unless the
    // event is itself a terminal cancellation. Compare whole Unix seconds
    // because Stripe timestamps have 1-second resolution while DB timestamps
    // may carry sub-second microseconds.
    if status != SubscriptionStatus::Canceled
        && subscription.current_period_end < existing.current_period_end.and_utc().timestamp()
    {
        txn.commit().await?;
        return Ok(());
    }

    let mut active_model: stripe_subscription::ActiveModel = existing.clone().into();
    active_model.status = Set(status.clone());
    active_model.current_period_start = Set(period_start);
    active_model.current_period_end = Set(period_end);
    active_model.cancel_at_period_end = Set(cancel_at_period_end);
    active_model.updated_at = Set(Utc::now().naive_utc());
    active_model.update(&txn).await?;

    // Keep the user cache in sync in both directions: clear when leaving
    // Active, and restore when returning to Active (e.g. PastDue -> Active).
    if status == SubscriptionStatus::Active {
        update_user_subscription_cache(
            &txn,
            existing.user_id,
            Some(existing.id),
            Some("stripe".to_string()),
            Some(existing.plan.clone()),
        )
        .await?;
    } else {
        let currently_active = user::Entity::find_by_id(existing.user_id)
            .one(&txn)
            .await?
            .map(|u| u.subscription_id == Some(existing.id))
            .unwrap_or(false);

        if currently_active {
            update_user_subscription_cache(&txn, existing.user_id, None, None, None).await?;
        }
    }

    txn.commit().await?;

    if status == SubscriptionStatus::Canceled && previous_status != SubscriptionStatus::Canceled {
        crate::metrics::business::record_subscription_canceled();
    }

    Ok(())
}

async fn handle_subscription_deleted<ExtraConfig: Clone + Send + Sync + 'static>(
    app: &App<ExtraConfig>,
    subscription: stripe::Subscription,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let stripe_sub_id = subscription.id.to_string();
    let txn = app.db.begin().await?;

    let existing = stripe_subscription::Entity::find()
        .filter(stripe_subscription::Column::StripeSubscriptionId.eq(&stripe_sub_id))
        .one(&txn)
        .await?;

    let Some(existing) = existing else {
        return Err(format!("subscription {stripe_sub_id} not yet created; retry later").into());
    };

    let previous_status = existing.status.clone();
    let mut active_model: stripe_subscription::ActiveModel = existing.clone().into();
    active_model.status = Set(SubscriptionStatus::Canceled);
    active_model.updated_at = Set(Utc::now().naive_utc());
    active_model.update(&txn).await?;

    let currently_active = user::Entity::find_by_id(existing.user_id)
        .one(&txn)
        .await?
        .map(|u| u.subscription_id == Some(existing.id))
        .unwrap_or(false);

    if currently_active {
        update_user_subscription_cache(&txn, existing.user_id, None, None, None).await?;
    }

    txn.commit().await?;

    if previous_status != SubscriptionStatus::Canceled {
        crate::metrics::business::record_subscription_canceled();
    }

    Ok(())
}

async fn handle_payment_succeeded<ExtraConfig: Clone + Send + Sync + 'static>(
    app: &App<ExtraConfig>,
    invoice: stripe::Invoice,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let stripe_sub_id = match &invoice.subscription {
        Some(stripe::Expandable::Id(id)) => id.to_string(),
        Some(stripe::Expandable::Object(s)) => s.id.to_string(),
        None => return Ok(()),
    };

    let txn = app.db.begin().await?;

    let existing = stripe_subscription::Entity::find()
        .filter(stripe_subscription::Column::StripeSubscriptionId.eq(&stripe_sub_id))
        .one(&txn)
        .await?;

    let Some(existing) = existing else {
        return Err(format!("subscription {stripe_sub_id} not yet created; retry later").into());
    };

    // Never resurrect a canceled subscription from a delayed or retried invoice.
    if existing.status == SubscriptionStatus::Canceled {
        txn.commit().await?;
        return Ok(());
    }

    let mut active_model: stripe_subscription::ActiveModel = existing.clone().into();
    if let Some(period_end) = invoice.period_end {
        // Ignore a replayed invoice from an earlier billing period (whole-second comparison).
        if period_end < existing.current_period_end.and_utc().timestamp() {
            txn.commit().await?;
            return Ok(());
        }
        active_model.current_period_end = Set(timestamp_to_naive(period_end));
    }
    active_model.status = Set(SubscriptionStatus::Active);
    active_model.updated_at = Set(Utc::now().naive_utc());
    active_model.update(&txn).await?;

    // Restore cached subscription access if a previous payment failure cleared it.
    update_user_subscription_cache(
        &txn,
        existing.user_id,
        Some(existing.id),
        Some("stripe".to_string()),
        Some(existing.plan.clone()),
    )
    .await?;

    txn.commit().await?;

    Ok(())
}

async fn handle_payment_failed<ExtraConfig: Clone + Send + Sync + 'static>(
    app: &App<ExtraConfig>,
    invoice: stripe::Invoice,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let stripe_sub_id = match &invoice.subscription {
        Some(stripe::Expandable::Id(id)) => id.to_string(),
        Some(stripe::Expandable::Object(s)) => s.id.to_string(),
        None => return Ok(()),
    };

    // Ignore a replayed failure for an invoice that was already paid.
    if invoice.paid == Some(true) {
        return Ok(());
    }

    // Read the current row before any network I/O so we never hold a DB
    // transaction open across an outbound Stripe API call.
    let preflight = stripe_subscription::Entity::find()
        .filter(stripe_subscription::Column::StripeSubscriptionId.eq(&stripe_sub_id))
        .one(&app.db)
        .await?;

    let Some(preflight) = preflight else {
        return Err(format!("subscription {stripe_sub_id} not yet created; retry later").into());
    };

    if preflight.status == SubscriptionStatus::Canceled {
        return Ok(());
    }
    if let Some(period_end) = invoice.period_end {
        if period_end < preflight.current_period_end.and_utc().timestamp() {
            return Ok(());
        }
    }

    let preflight_updated_at = preflight.updated_at;

    // Before revoking an Active subscription, confirm Stripe's authoritative
    // live status outside the DB transaction. If Stripe cannot be reached,
    // return an error (500) so Stripe retries rather than blindly revoking
    // access from a customer whose payment already succeeded.
    let mut target_status = SubscriptionStatus::PastDue;
    if preflight.status == SubscriptionStatus::Active {
        if let Some(cfg) = &app.config.stripe {
            let sub_id = stripe_sub_id
                .parse::<stripe::SubscriptionId>()
                .map_err(|e| format!("invalid stripe subscription id {stripe_sub_id}: {e}"))?;
            let client = stripe::Client::new(&cfg.secret_key);
            let live = stripe::Subscription::retrieve(&client, &sub_id, &[])
                .await
                .map_err(|e| {
                    format!(
                        "could not verify subscription {stripe_sub_id} with Stripe before revoking access: {e}"
                    )
                })?;
            let live_status = stripe_status_to_ours(&live.status);
            if live_status == SubscriptionStatus::Active {
                return Ok(());
            }
            target_status = live_status;
        }
    }

    let txn = app.db.begin().await?;

    // Re-read inside the transaction so any concurrent update that landed
    // during the Stripe HTTP call is respected.
    let existing = stripe_subscription::Entity::find()
        .filter(stripe_subscription::Column::StripeSubscriptionId.eq(&stripe_sub_id))
        .one(&txn)
        .await?;

    let Some(existing) = existing else {
        return Err(format!("subscription {stripe_sub_id} not yet created; retry later").into());
    };

    // Canceled is terminal; never downgrade a canceled subscription back to PastDue.
    if existing.status == SubscriptionStatus::Canceled {
        txn.commit().await?;
        return Ok(());
    }
    if let Some(period_end) = invoice.period_end {
        if period_end < existing.current_period_end.and_utc().timestamp() {
            txn.commit().await?;
            return Ok(());
        }
    }

    // Optimistic concurrency guard: if another webhook (such as a concurrent
    // `invoice.payment_succeeded`) modified the row while our Stripe HTTP
    // verification was in flight, refuse to overwrite it and return 500 so
    // Stripe retries against the fresher state.
    let previous_status = existing.status.clone();
    // Use `set(ActiveModel)` rather than `col_expr` so SeaORM applies the
    // PostgreSQL `subscription_status` enum cast on `status`.
    let updated = stripe_subscription::Entity::update_many()
        .set(stripe_subscription::ActiveModel {
            status: Set(target_status.clone()),
            updated_at: Set(Utc::now().naive_utc()),
            ..Default::default()
        })
        .filter(stripe_subscription::Column::Id.eq(existing.id))
        .filter(stripe_subscription::Column::UpdatedAt.eq(preflight_updated_at))
        .exec(&txn)
        .await?;

    if updated.rows_affected == 0 {
        return Err(format!(
            "subscription {stripe_sub_id} changed concurrently during payment_failed; retry later"
        )
        .into());
    }

    let currently_active = user::Entity::find_by_id(existing.user_id)
        .one(&txn)
        .await?
        .map(|u| u.subscription_id == Some(existing.id))
        .unwrap_or(false);

    if currently_active {
        update_user_subscription_cache(&txn, existing.user_id, None, None, None).await?;
    }

    txn.commit().await?;

    if target_status == SubscriptionStatus::Canceled
        && previous_status != SubscriptionStatus::Canceled
    {
        crate::metrics::business::record_subscription_canceled();
    }

    Ok(())
}

/// Map Stripe subscription status into our 3-state model while preserving the
/// terminal vs recoverable boundary:
/// - `Active` / `Trialing` -> `Active` (grants access)
/// - `PastDue` / `Incomplete` / `Unpaid` / `Paused` -> `PastDue` (no access, recoverable)
/// - `Canceled` / `IncompleteExpired` -> `Canceled` (strictly terminal)
fn stripe_status_to_ours(status: &stripe::SubscriptionStatus) -> SubscriptionStatus {
    match status {
        stripe::SubscriptionStatus::Active | stripe::SubscriptionStatus::Trialing => {
            SubscriptionStatus::Active
        }
        stripe::SubscriptionStatus::PastDue
        | stripe::SubscriptionStatus::Incomplete
        | stripe::SubscriptionStatus::Unpaid
        | stripe::SubscriptionStatus::Paused => SubscriptionStatus::PastDue,
        stripe::SubscriptionStatus::Canceled | stripe::SubscriptionStatus::IncompleteExpired => {
            SubscriptionStatus::Canceled
        }
    }
}

fn timestamp_to_naive(ts: stripe::Timestamp) -> NaiveDateTime {
    DateTime::from_timestamp(ts, 0)
        .unwrap_or_else(Utc::now)
        .naive_utc()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::database::migrations::Migrator;
    use crate::tests::{no_fixtures, setup_test, test_boot, verified_user};
    use axum::Router;

    fn empty_router(_app: App) -> Router {
        Router::new()
    }

    async fn insert_canceled_sub(
        db: &sea_orm::DatabaseConnection,
        user_id: Uuid,
        stripe_sub_id: &str,
    ) -> stripe_subscription::Model {
        let now = Utc::now().naive_utc();
        stripe_subscription::ActiveModel {
            user_id: Set(user_id),
            stripe_customer_id: Set("cus_test123".to_string()),
            stripe_subscription_id: Set(stripe_sub_id.to_string()),
            plan: Set("pro".to_string()),
            status: Set(SubscriptionStatus::Canceled),
            current_period_start: Set(now),
            current_period_end: Set(now + chrono::Duration::days(30)),
            cancel_at_period_end: Set(true),
            created_at: Set(now),
            updated_at: Set(now),
            ..Default::default()
        }
        .insert(db)
        .await
        .unwrap()
    }

    #[tokio::test]
    async fn payment_succeeded_after_cancellation_does_not_restore_access() {
        let t = setup_test::<Migrator, _>(test_boot(empty_router), no_fixtures).await;
        let u = verified_user(&t.db, "canceled@example.com", "password123").await;
        let sub = insert_canceled_sub(&t.db, u.id, "sub_canceled_1").await;

        let invoice = stripe::Invoice {
            subscription: Some(stripe::Expandable::Id("sub_canceled_1".parse().unwrap())),
            period_end: Some((Utc::now() + chrono::Duration::days(60)).timestamp()),
            ..Default::default()
        };

        handle_payment_succeeded(&t.app(), invoice).await.unwrap();

        let reloaded_sub = stripe_subscription::Entity::find_by_id(sub.id)
            .one(&t.db)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(reloaded_sub.status, SubscriptionStatus::Canceled);

        let reloaded_user = user::Entity::find_by_id(u.id)
            .one(&t.db)
            .await
            .unwrap()
            .unwrap();
        assert!(reloaded_user.subscription_id.is_none());
        assert!(reloaded_user.subscription_plan.is_none());
    }

    #[tokio::test]
    async fn subscription_updated_active_after_cancellation_does_not_restore_access() {
        let t = setup_test::<Migrator, _>(test_boot(empty_router), no_fixtures).await;
        let u = verified_user(&t.db, "canceled2@example.com", "password123").await;
        let sub = insert_canceled_sub(&t.db, u.id, "sub_canceled_2").await;

        let stripe_sub = stripe::Subscription {
            id: "sub_canceled_2".parse().unwrap(),
            status: stripe::SubscriptionStatus::Active,
            current_period_start: Utc::now().timestamp(),
            current_period_end: (Utc::now() + chrono::Duration::days(60)).timestamp(),
            ..Default::default()
        };

        handle_subscription_updated(&t.app(), stripe_sub)
            .await
            .unwrap();

        let reloaded_sub = stripe_subscription::Entity::find_by_id(sub.id)
            .one(&t.db)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(reloaded_sub.status, SubscriptionStatus::Canceled);

        let reloaded_user = user::Entity::find_by_id(u.id)
            .one(&t.db)
            .await
            .unwrap()
            .unwrap();
        assert!(reloaded_user.subscription_id.is_none());
        assert!(reloaded_user.subscription_plan.is_none());
    }

    #[tokio::test]
    async fn unknown_subscription_returns_err_so_stripe_retries() {
        let t = setup_test::<Migrator, _>(test_boot(empty_router), no_fixtures).await;
        let stripe_sub = stripe::Subscription {
            id: "sub_missing_1".parse().unwrap(),
            status: stripe::SubscriptionStatus::Active,
            ..Default::default()
        };

        assert!(handle_subscription_updated(&t.app(), stripe_sub)
            .await
            .is_err());
    }

    #[tokio::test]
    async fn retried_incomplete_event_does_not_downgrade_active_subscription() {
        let t = setup_test::<Migrator, _>(test_boot(empty_router), no_fixtures).await;
        let u = verified_user(&t.db, "active_sub@example.com", "password123").await;
        let now = Utc::now().naive_utc();
        let sub = stripe_subscription::ActiveModel {
            user_id: Set(u.id),
            stripe_customer_id: Set("cus_inc".to_string()),
            stripe_subscription_id: Set("sub_inc_1".to_string()),
            plan: Set("pro".to_string()),
            status: Set(SubscriptionStatus::Active),
            current_period_start: Set(now),
            current_period_end: Set(now + chrono::Duration::days(30)),
            cancel_at_period_end: Set(false),
            created_at: Set(now),
            updated_at: Set(now),
            ..Default::default()
        }
        .insert(&t.db)
        .await
        .unwrap();
        update_user_subscription_cache(
            &t.db,
            u.id,
            Some(sub.id),
            Some("stripe".to_string()),
            Some("pro".to_string()),
        )
        .await
        .unwrap();

        let delayed_incomplete = stripe::Subscription {
            id: "sub_inc_1".parse().unwrap(),
            status: stripe::SubscriptionStatus::Incomplete,
            current_period_start: Utc::now().timestamp(),
            current_period_end: (Utc::now() + chrono::Duration::days(30)).timestamp(),
            ..Default::default()
        };
        handle_subscription_updated(&t.app(), delayed_incomplete)
            .await
            .unwrap();

        let reloaded_sub = stripe_subscription::Entity::find_by_id(sub.id)
            .one(&t.db)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(reloaded_sub.status, SubscriptionStatus::Active);

        let reloaded_user = user::Entity::find_by_id(u.id)
            .one(&t.db)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(reloaded_user.subscription_id, Some(sub.id));
    }

    #[tokio::test]
    async fn paused_and_unpaid_subscriptions_recover_when_paid_or_resumed() {
        let t = setup_test::<Migrator, _>(test_boot(empty_router), no_fixtures).await;
        let u = verified_user(&t.db, "paused@example.com", "password123").await;
        let now = Utc::now().naive_utc();
        let sub = stripe_subscription::ActiveModel {
            user_id: Set(u.id),
            stripe_customer_id: Set("cus_pause".to_string()),
            stripe_subscription_id: Set("sub_pause_1".to_string()),
            plan: Set("pro".to_string()),
            status: Set(SubscriptionStatus::Active),
            current_period_start: Set(now),
            current_period_end: Set(now + chrono::Duration::days(30)),
            cancel_at_period_end: Set(false),
            created_at: Set(now),
            updated_at: Set(now),
            ..Default::default()
        }
        .insert(&t.db)
        .await
        .unwrap();
        update_user_subscription_cache(
            &t.db,
            u.id,
            Some(sub.id),
            Some("stripe".to_string()),
            Some("pro".to_string()),
        )
        .await
        .unwrap();

        // Pause -> non-terminal PastDue, user access revoked.
        let paused = stripe::Subscription {
            id: "sub_pause_1".parse().unwrap(),
            status: stripe::SubscriptionStatus::Paused,
            current_period_start: Utc::now().timestamp(),
            current_period_end: (Utc::now() + chrono::Duration::days(30)).timestamp(),
            ..Default::default()
        };
        handle_subscription_updated(&t.app(), paused).await.unwrap();
        let reloaded_sub = stripe_subscription::Entity::find_by_id(sub.id)
            .one(&t.db)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(reloaded_sub.status, SubscriptionStatus::PastDue);
        let reloaded_user = user::Entity::find_by_id(u.id)
            .one(&t.db)
            .await
            .unwrap()
            .unwrap();
        assert!(reloaded_user.subscription_id.is_none());

        // Resume -> Active, user access restored.
        let resumed = stripe::Subscription {
            id: "sub_pause_1".parse().unwrap(),
            status: stripe::SubscriptionStatus::Active,
            current_period_start: Utc::now().timestamp(),
            current_period_end: (Utc::now() + chrono::Duration::days(60)).timestamp(),
            ..Default::default()
        };
        handle_subscription_updated(&t.app(), resumed)
            .await
            .unwrap();
        let reloaded_sub = stripe_subscription::Entity::find_by_id(sub.id)
            .one(&t.db)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(reloaded_sub.status, SubscriptionStatus::Active);
        let reloaded_user = user::Entity::find_by_id(u.id)
            .one(&t.db)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(reloaded_user.subscription_id, Some(sub.id));
    }

    #[tokio::test]
    async fn stale_payment_failed_from_earlier_period_does_not_revoke_active_access() {
        let t = setup_test::<Migrator, _>(test_boot(empty_router), no_fixtures).await;
        let u = verified_user(&t.db, "stale_fail@example.com", "password123").await;
        let now = Utc::now().naive_utc();
        let sub = stripe_subscription::ActiveModel {
            user_id: Set(u.id),
            stripe_customer_id: Set("cus_sf".to_string()),
            stripe_subscription_id: Set("sub_sf_1".to_string()),
            plan: Set("pro".to_string()),
            status: Set(SubscriptionStatus::Active),
            current_period_start: Set(now),
            current_period_end: Set(now + chrono::Duration::days(30)),
            cancel_at_period_end: Set(false),
            created_at: Set(now),
            updated_at: Set(now),
            ..Default::default()
        }
        .insert(&t.db)
        .await
        .unwrap();
        update_user_subscription_cache(
            &t.db,
            u.id,
            Some(sub.id),
            Some("stripe".to_string()),
            Some("pro".to_string()),
        )
        .await
        .unwrap();

        let earlier_failed_invoice = stripe::Invoice {
            subscription: Some(stripe::Expandable::Id("sub_sf_1".parse().unwrap())),
            period_end: Some((Utc::now() - chrono::Duration::seconds(5)).timestamp()),
            ..Default::default()
        };
        handle_payment_failed(&t.app(), earlier_failed_invoice)
            .await
            .unwrap();

        let reloaded_sub = stripe_subscription::Entity::find_by_id(sub.id)
            .one(&t.db)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(reloaded_sub.status, SubscriptionStatus::Active);

        let reloaded_user = user::Entity::find_by_id(u.id)
            .one(&t.db)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(reloaded_user.subscription_id, Some(sub.id));
    }

    #[tokio::test]
    async fn unpaid_checkout_fallback_does_not_grant_active_access() {
        let t = setup_test::<Migrator, _>(test_boot(empty_router), no_fixtures).await;
        let u = verified_user(&t.db, "unpaid_co@example.com", "password123").await;

        let session = stripe::CheckoutSession {
            customer: Some(stripe::Expandable::Id("cus_unpaid".parse().unwrap())),
            subscription: Some(stripe::Expandable::Id("sub_unpaid_1".parse().unwrap())),
            payment_status: stripe::CheckoutSessionPaymentStatus::Unpaid,
            metadata: Some(std::collections::HashMap::from([
                ("user_id".to_string(), u.id.to_string()),
                ("plan".to_string(), "pro".to_string()),
            ])),
            ..Default::default()
        };

        handle_checkout_completed(&t.app(), session).await.unwrap();

        let sub = stripe_subscription::Entity::find()
            .filter(stripe_subscription::Column::StripeSubscriptionId.eq("sub_unpaid_1"))
            .one(&t.db)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(sub.status, SubscriptionStatus::PastDue);

        let reloaded_user = user::Entity::find_by_id(u.id)
            .one(&t.db)
            .await
            .unwrap()
            .unwrap();
        assert!(reloaded_user.subscription_id.is_none());
    }

    #[tokio::test]
    async fn payment_failed_returns_err_and_keeps_active_access_if_stripe_verify_fails() {
        let t = setup_test::<Migrator, _>(test_boot(empty_router), no_fixtures).await;
        let u = verified_user(&t.db, "verify_fail@example.com", "password123").await;
        let now = Utc::now().naive_utc();
        let sub = stripe_subscription::ActiveModel {
            user_id: Set(u.id),
            stripe_customer_id: Set("cus_vf".to_string()),
            stripe_subscription_id: Set("sub_verify_fail_1".to_string()),
            plan: Set("pro".to_string()),
            status: Set(SubscriptionStatus::Active),
            current_period_start: Set(now),
            current_period_end: Set(now + chrono::Duration::days(30)),
            cancel_at_period_end: Set(false),
            created_at: Set(now),
            updated_at: Set(now),
            ..Default::default()
        }
        .insert(&t.db)
        .await
        .unwrap();
        update_user_subscription_cache(
            &t.db,
            u.id,
            Some(sub.id),
            Some("stripe".to_string()),
            Some("pro".to_string()),
        )
        .await
        .unwrap();

        let mut app = t.app();
        app.config.stripe = Some(crate::config::StripeConfig {
            secret_key: "sk_test_invalid".to_string(),
            webhook_secret: "whsec_test".to_string(),
            admin_token: "admin".to_string(),
            price_ids: std::collections::HashMap::new(),
            success_url: "http://localhost/ok".to_string(),
            cancel_url: "http://localhost/cancel".to_string(),
            portal_return_url: "http://localhost/portal".to_string(),
            automatic_tax: false,
        });

        let failed_invoice = stripe::Invoice {
            subscription: Some(stripe::Expandable::Id("sub_verify_fail_1".parse().unwrap())),
            period_end: Some((Utc::now() + chrono::Duration::days(30)).timestamp()),
            ..Default::default()
        };

        assert!(
            handle_payment_failed(&app, failed_invoice).await.is_err(),
            "failed Stripe verification must return Err so Stripe retries"
        );

        let reloaded_sub = stripe_subscription::Entity::find_by_id(sub.id)
            .one(&t.db)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(reloaded_sub.status, SubscriptionStatus::Active);

        let reloaded_user = user::Entity::find_by_id(u.id)
            .one(&t.db)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(reloaded_user.subscription_id, Some(sub.id));
    }

    #[tokio::test]
    async fn payment_failed_marks_active_subscription_past_due_and_clears_cache() {
        let t = setup_test::<Migrator, _>(test_boot(empty_router), no_fixtures).await;
        let u = verified_user(&t.db, "pay_fail@example.com", "password123").await;
        let now = Utc::now().naive_utc();
        let sub = stripe_subscription::ActiveModel {
            user_id: Set(u.id),
            stripe_customer_id: Set("cus_pf".to_string()),
            stripe_subscription_id: Set("sub_pf_1".to_string()),
            plan: Set("pro".to_string()),
            status: Set(SubscriptionStatus::Active),
            current_period_start: Set(now),
            current_period_end: Set(now + chrono::Duration::days(30)),
            cancel_at_period_end: Set(false),
            created_at: Set(now),
            updated_at: Set(now),
            ..Default::default()
        }
        .insert(&t.db)
        .await
        .unwrap();
        update_user_subscription_cache(
            &t.db,
            u.id,
            Some(sub.id),
            Some("stripe".to_string()),
            Some("pro".to_string()),
        )
        .await
        .unwrap();

        let failed_invoice = stripe::Invoice {
            subscription: Some(stripe::Expandable::Id("sub_pf_1".parse().unwrap())),
            period_end: Some((Utc::now() + chrono::Duration::days(30)).timestamp()),
            ..Default::default()
        };
        handle_payment_failed(&t.app(), failed_invoice)
            .await
            .unwrap();

        let reloaded_sub = stripe_subscription::Entity::find_by_id(sub.id)
            .one(&t.db)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(reloaded_sub.status, SubscriptionStatus::PastDue);

        let reloaded_user = user::Entity::find_by_id(u.id)
            .one(&t.db)
            .await
            .unwrap()
            .unwrap();
        assert!(reloaded_user.subscription_id.is_none());
        assert!(reloaded_user.subscription_plan.is_none());
    }
}
