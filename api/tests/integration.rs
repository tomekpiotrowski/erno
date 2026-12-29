mod integration {
    mod account;
    mod auth_delete_account;
    mod auth_login;
    mod auth_logout;
    mod auth_password_reset;
    mod auth_refresh;
    mod auth_register;
    mod auth_resend_verification;
    mod auth_verify_email;
    #[cfg(feature = "stripe")]
    mod billing_router;
    mod boot;
    mod commands_users;
    mod emails;
    mod jobs_advisory_lock;
    mod metrics_db_stats;
    mod router;
    mod storage;
    mod web_app;
}
