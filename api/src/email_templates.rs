//! Optional branded HTML email templates loaded from `email_templates_dir`.

use std::collections::HashMap;
use std::path::Path;

/// Known built-in template file stems under `email_templates_dir`.
#[derive(Debug, Clone, Copy)]
pub enum EmailTemplate {
    Verification,
    PasswordReset,
    AlreadyRegistered,
}

impl EmailTemplate {
    fn file_name(self) -> &'static str {
        match self {
            Self::Verification => "verification.html",
            Self::PasswordReset => "password_reset.html",
            Self::AlreadyRegistered => "already_registered.html",
        }
    }
}

/// Load a named template file from `templates_dir` and substitute `{{key}}`
/// placeholders. Returns `None` when no templates dir is configured, the file
/// name is unsafe, or the file is missing.
pub fn render_template_file(
    templates_dir: Option<&str>,
    file_name: &str,
    vars: &HashMap<&str, String>,
) -> Option<String> {
    let dir = templates_dir?;
    if file_name.contains('/') || file_name.contains('\\') || file_name.contains("..") {
        return None;
    }
    let path = Path::new(dir).join(file_name);
    let mut body = std::fs::read_to_string(&path).ok()?;
    for (key, value) in vars {
        body = body.replace(&format!("{{{{{key}}}}}"), value);
    }
    Some(body)
}

/// Load a built-in template from disk and substitute `{{key}}` placeholders.
/// Returns `None` when no templates dir is configured or the file is missing.
pub fn render_template(
    templates_dir: Option<&str>,
    template: EmailTemplate,
    vars: &HashMap<&str, String>,
) -> Option<String> {
    render_template_file(templates_dir, template.file_name(), vars)
}

/// Render a built-in template or return the provided plain fallback HTML.
pub fn render_or_fallback(
    templates_dir: Option<&str>,
    template: EmailTemplate,
    vars: &HashMap<&str, String>,
    fallback: String,
) -> String {
    render_template(templates_dir, template, vars).unwrap_or(fallback)
}

/// Common placeholders for auth emails.
pub fn base_vars(email: &str, app_url: &str, expiry_hours: u64) -> HashMap<&'static str, String> {
    let mut map = HashMap::new();
    let app_url = app_url.trim_end_matches('/');
    map.insert("email", email.to_string());
    map.insert("expiry_hours", expiry_hours.to_string());
    map.insert("login_url", format!("{app_url}/login"));
    map
}
