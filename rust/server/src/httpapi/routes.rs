//! The routes, with the gate in front of each.
//!
//! A gate is `Session` for the dashboard, `Token` for any machine token, and `Admin` for the session or the master
//! token only: a shared inference key must not redirect an alert channel, install a body filter or change the
//! routing. The channel list needs a write gate too, because a webhook url IS the credential for Slack, Discord and
//! ntfy.

use std::sync::Arc;

use super::http::{Req, Writer};
use super::{Api, BoxFuture};

/// Who may pass.
#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Gate {
    Open,
    Session,
    Token,
    Admin,
}

type Handler = for<'a> fn(&'a Arc<Api>, &'a mut Req, &'a mut Writer) -> BoxFuture<'a, ()>;

pub struct Route {
    /// "METHOD /path", as Go's ServeMux reads it.
    pub pattern: &'static str,
    pub gate: Gate,
    pub handler: Handler,
}

macro_rules! routes {
    ($($pattern:literal $gate:ident $handler:ident;)*) => {
        &[$(Route { pattern: $pattern, gate: Gate::$gate, handler: |api, r, w| Box::pin(api.$handler(r, w)) }),*]
    };
}

pub static ROUTES: &[Route] = routes! {
    "GET /openapi.json" Open openapi;
    "GET /v1/models" Token models;
    "GET /v1/models/{model...}" Token model;
    "/v1/{path...}" Token v1;
    "GET /api/providers" Token api_providers;
    "GET /api/accounts" Token list_accounts;
    "POST /api/accounts/{id}/active" Admin set_active;
    "POST /api/accounts/{id}/provider" Admin set_provider;
    "GET /api/usage" Token usage;
    "GET /api/quota" Token quota_api;
    "GET /quota" Session quota_page;
    "POST /quota/{id}/reset" Session claim_reset;
    "GET /ui-settings/{key}" Session get_ui_setting;
    "POST /ui-settings/{key}" Session set_ui_setting;
    "GET /api/drift/changes" Token drift_changes;
    "POST /api/drift/ack" Admin drift_ack;
    "GET /api/drift/fields" Token drift_fields;
    "POST /api/drift/seed" Admin drift_seed;
    "GET /notify" Session notify_info;
    "POST /notify/channels" Session put_channel;
    "PUT /notify/channels/{id}" Session put_channel;
    "DELETE /notify/channels/{id}" Session delete_channel;
    "POST /notify/channels/{id}/test" Session test_channel;
    "GET /errors/review" Session error_review;
    "POST /errors/review" Session error_review;
    "GET /errors/verdicts" Session error_verdicts;
    "GET /api/notify" Admin notify_info;
    "POST /api/notify/channels" Admin put_channel;
    "PUT /api/notify/channels/{id}" Admin put_channel;
    "DELETE /api/notify/channels/{id}" Admin delete_channel;
    "POST /api/notify/channels/{id}/test" Admin test_channel;
    "GET /api/errors/review" Token error_review;
    "POST /api/errors/review" Admin error_review;
    "GET /api/errors/verdicts" Token error_verdicts;
    "GET /errors" Session errors_list;
    "GET /errors/stats" Session error_stats;
    "GET /errors/{id}" Session error_get;
    "GET /api/errors" Token errors_list;
    "GET /api/errors/stats" Token error_stats;
    "GET /api/errors/{id}" Token error_get;
    "GET /drift/changes" Session drift_changes;
    "GET /drift/review" Session drift_review;
    "POST /drift/review" Session drift_review;
    "GET /api/drift/review" Token drift_review;
    "POST /api/drift/review" Admin drift_review;
    "POST /drift/ack" Session drift_ack;
    "GET /drift/fields" Session drift_fields;
    "GET /api/filters" Token list_filters;
    "POST /api/filters" Admin save_filter;
    "DELETE /api/filters/{id}" Admin delete_filter;
    "POST /api/filters/{id}/delete" Admin delete_filter;
    "POST /mcp" Token mcp;
    "GET /mcp" Token mcp_get;
    "GET /accounts" Session list_accounts;
    "POST /accounts" Session create_account;
    "POST /accounts/{id}/delete" Session delete_account;
    "GET /accounts/{id}/models" Session models_for_account;
    "POST /accounts/{id}/active" Session set_active;
    "POST /accounts/{id}/label" Session set_label;
    "POST /accounts/{id}/provider" Session set_provider;
    "POST /accounts/{id}/test" Session test_account;
    "GET /account-tests" Session account_tests;
    "POST /api/accounts/{id}/test" Admin test_account;
    "GET /providers" Session list_providers;
    "GET /providers/{id}/models" Session provider_model_list;
    "GET /providers/{id}/model-table" Session provider_model_table;
    "POST /providers/{id}/models/active" Session set_models_active;
    "POST /providers/{id}/models/delete" Session delete_models;
    "POST /providers/{id}/models/test" Session test_model;
    "GET /providers/{id}/rotation" Session get_rotation;
    "POST /providers/{id}/rotation" Session set_rotation;
    "GET /api/providers/{id}/rotation" Token get_rotation;
    "POST /api/providers/{id}/rotation" Admin set_rotation;
    "GET /providers/{id}/model-policy" Session get_model_policy;
    "POST /providers/{id}/model-policy" Session set_model_policy;
    "GET /api/providers/{id}/model-policy" Token get_model_policy;
    "POST /api/providers/{id}/model-policy" Admin set_model_policy;
    "GET /api/providers/{id}/models" Token provider_model_table;
    "GET /api/profiles" Token list_profiles;
    "POST /api/profiles" Admin create_profile;
    "PUT /api/profiles/{id}" Admin update_profile;
    "DELETE /api/profiles/{id}" Admin delete_profile;
    "GET /api/profiles/{id}/models" Token profile_models_handler;
    "GET /api/profiles/{id}/rotation" Token profile_rotation_handler;
    "GET /profiles" Session list_profiles;
    "POST /profiles" Session create_profile;
    "PUT /profiles/{id}" Session update_profile;
    "POST /profiles/{id}/delete" Session delete_profile;
    "GET /profiles/{id}/models" Session profile_models_handler;
    "GET /profiles/{id}/rotation" Session profile_rotation_handler;
    "GET /api/providers/{id}/models/raw" Token provider_models_raw;
    "GET /api/provider-defs" Token list_defs;
    "GET /api/provider-defs/{id}" Token get_def;
    "POST /api/provider-defs" Admin put_def;
    "DELETE /api/provider-defs/{id}" Admin delete_def;
    "GET /provider-defs" Session list_defs;
    "GET /provider-defs/{id}" Session get_def;
    "POST /provider-defs" Session put_def;
    "POST /provider-defs/{id}/delete" Session delete_def;
    "GET /api/rankings" Token rankings;
    "POST /api/rankings/refresh" Admin refresh_rankings;
    "POST /api/rankings/alias" Admin set_arena_alias;
    "GET /rankings" Session rankings;
    "POST /rankings/refresh" Session refresh_rankings;
    "POST /rankings/alias" Session set_arena_alias;
    "POST /api/providers/{id}/models/active" Admin set_models_active;
    "POST /api/providers/{id}/models/delete" Admin delete_models;
    "POST /api/providers/{id}/models/test" Admin test_model;
    "GET /icons/{name}" Open icon;
    "GET /favicon.svg" Open site_icon;
    "GET /favicon.ico" Open site_icon;
    "GET /apple-touch-icon.png" Open site_icon;
    "POST /oauth/{provider}/start" Session login_start;
    "POST /oauth/{provider}/finish" Session login_finish;
    "POST /oauth/github/poll" Session github_device_poll;
    "POST /oauth/{provider}/poll" Session device_poll;
    "GET /keys" Session list_keys;
    "POST /keys" Session create_key;
    "POST /keys/{id}/reveal" Session reveal_key;
    "POST /keys/{id}/active" Session set_key_active;
    "POST /keys/{id}/trusted" Session set_key_trusted;
    "POST /keys/{id}/models" Session set_key_models;
    "POST /keys/{id}/limits" Session set_key_limits;
    "GET /keys/{id}/usage" Session key_usage;
    "POST /keys/{id}/delete" Session delete_key;
    "GET /filters" Session list_filters;
    "POST /filters" Session save_filter;
    "POST /filters/{id}/delete" Session delete_filter;
    "GET /usage" Session usage;
    "GET /login" Open login_form;
    "POST /login" Open login_submit;
    "POST /logout" Open logout;
    "POST /api/contracts/traces/{id}/half" Token contract_trace_half;
    "GET /api/contracts/traces/{id}" Token contract_trace_status;
    "GET /api/contracts/policy" Token contract_policy;
    "GET /api/contracts" Token contract_index;
    "GET /api/contracts/models/{model}" Token contract_model_details;
    "GET /api/contracts/findings" Token contract_findings;
    "GET /api/contracts/fixtures/{traceId}" Token contract_fixture;
    "POST /api/contracts/findings/{id}/resolve" Token contract_resolve_finding;
    "GET /api/contracts/traces" Token contract_traces_list;
    "GET /api/contracts/findings/{id}/history" Token contract_finding_history;
    "GET /api/contracts/signatures" Token contract_signatures_list;
    "POST /api/contracts/signatures/verdict" Admin contract_review_signature;
    "GET /{$}" Session dashboard;
};
