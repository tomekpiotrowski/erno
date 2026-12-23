//! Business lifecycle Prometheus counters.
//!
//! Incremented on account and subscription transitions so applications can
//! track growth and churn without maintaining a separate database event log.

pub fn record_user_registered() {
    metrics::counter!("erno_users_registered_total").increment(1);
}

pub fn record_user_verified() {
    metrics::counter!("erno_users_verified_total").increment(1);
}

pub fn record_user_deleted() {
    metrics::counter!("erno_users_deleted_total").increment(1);
}

pub fn record_subscription_activated() {
    metrics::counter!("erno_subscriptions_activated_total").increment(1);
}

pub fn record_subscription_canceled() {
    metrics::counter!("erno_subscriptions_canceled_total").increment(1);
}

pub fn record_subscription_gifted() {
    metrics::counter!("erno_subscriptions_gifted_total").increment(1);
}
