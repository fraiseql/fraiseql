//! The environment variables a declared observer's actions name, checked at boot.
//!
//! A webhook or Slack action can take its URL, its signing secret and its header values
//! from the environment, and dispatch reads them at each delivery. The environment of a
//! running process does not change, so a variable that is unset or empty at boot is
//! unset or empty at every delivery: each one would be dead-lettered.

use fraiseql_core::schema::ObserverDefinition;
use fraiseql_guard::deployment::Deployment;
use fraiseql_observers::ActionConfig;

/// One variable a declared action names that holds no value.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MissingVariable {
    /// The observer that declares the action.
    pub observer: String,
    /// The action's position in the observer's `actions`, from 0.
    pub action:   usize,
    /// The key naming the variable, as the declaration spells it (`headers_env.<header>`
    /// for a header).
    pub key:      String,
    /// The variable's name.
    pub variable: String,
}

impl std::fmt::Display for MissingVariable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "observer `{}`, action {}: `{}` names {}, which is not set or is empty",
            self.observer, self.action, self.key, self.variable
        )
    }
}

/// Every variable the declared observers' actions read at delivery that holds no value
/// now, in declaration order.
///
/// An action whose declaration does not parse is left to the runtime, which refuses it
/// when it loads the observer.
#[must_use]
pub fn missing_variables(declared: &[ObserverDefinition]) -> Vec<MissingVariable> {
    let mut missing = Vec::new();
    for observer in declared {
        for (index, action) in observer.actions.iter().enumerate() {
            let Ok(action) = serde_json::from_value::<ActionConfig>(action.clone()) else {
                continue;
            };
            for (key, variable) in variables_read_at_delivery(&action) {
                if !is_set(&variable) {
                    missing.push(MissingVariable {
                        observer: observer.name.clone(),
                        action: index,
                        key,
                        variable,
                    });
                }
            }
        }
    }
    missing
}

/// The `(key, variable)` pairs dispatch reads for `action`. A literal URL is used in place
/// of `url_env`, so the variable is read only when no literal is declared.
fn variables_read_at_delivery(action: &ActionConfig) -> Vec<(String, String)> {
    let mut read = Vec::new();
    match action {
        ActionConfig::Webhook {
            url,
            url_env,
            headers_env,
            signing_secret_env,
            ..
        } => {
            if let (None, Some(variable)) = (url, url_env) {
                read.push(("url_env".to_string(), variable.clone()));
            }
            if let Some(variable) = signing_secret_env {
                read.push(("signing_secret_env".to_string(), variable.clone()));
            }
            let mut headers: Vec<_> = headers_env.iter().collect();
            headers.sort();
            for (header, variable) in headers {
                read.push((format!("headers_env.{header}"), variable.clone()));
            }
        },
        ActionConfig::Slack {
            webhook_url: None,
            webhook_url_env: Some(variable),
            ..
        } => {
            read.push(("webhook_url_env".to_string(), variable.clone()));
        },
        _ => {},
    }
    read
}

/// What a key reads its variable as: `headers_env.<header>` is a header value whatever the
/// header, and every other key is its own use.
fn read_as(key: &str) -> &str {
    if key.starts_with("headers_env.") {
        "headers_env"
    } else {
        key
    }
}

/// Where an action delivers: its literal URL, or the variable naming it. A literal is
/// used in place of the variable, as dispatch does.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum Destination {
    Url(String),
    UrlEnv(String),
}

fn destination(action: &ActionConfig) -> Option<Destination> {
    let (url, url_env) = match action {
        ActionConfig::Webhook { url, url_env, .. } => (url, url_env),
        ActionConfig::Slack {
            webhook_url,
            webhook_url_env,
            ..
        } => (webhook_url, webhook_url_env),
        _ => return None,
    };
    url.clone()
        .map(Destination::Url)
        .or_else(|| url_env.clone().map(Destination::UrlEnv))
}

/// The `(use, variable, destination)` triples a set of declared actions reads at delivery.
///
/// The declared actions are the schema's: what the deployment set aside for observers to
/// read. At create and update they are the compiled schema's observers; at load, the
/// schema-managed rows of `tb_observer`, which the admin API cannot write.
#[derive(Debug, Default)]
pub struct DeclaredUses(std::collections::HashSet<(String, String, Destination)>);

impl DeclaredUses {
    /// The uses `actions` make of their variables.
    pub fn of(actions: impl IntoIterator<Item = ActionConfig>) -> Self {
        Self(
            actions
                .into_iter()
                .filter_map(|action| destination(&action).map(|to| (action, to)))
                .flat_map(|(action, to)| {
                    variables_read_at_delivery(&action).into_iter().map(move |(key, variable)| {
                        (read_as(&key).to_string(), variable, to.clone())
                    })
                })
                .collect(),
        )
    }

    /// The uses the compiled schema's observers make. An action that does not parse
    /// declares nothing.
    #[must_use]
    pub fn of_declared(declared: &[ObserverDefinition]) -> Self {
        Self::of(
            declared
                .iter()
                .flat_map(|observer| &observer.actions)
                .filter_map(|action| serde_json::from_value::<ActionConfig>(action.clone()).ok()),
        )
    }

    /// The `(key, variable)` pairs `action` reads at delivery that none of these reads for
    /// the same use and the same destination, in the order dispatch reads them.
    ///
    /// A variable is matched with its use, so one a declared action signs with is not
    /// thereby a header value; and with its destination, so a value goes only where the
    /// declaring observer sends it. A destination named by a variable matches only that
    /// variable: an action with a literal URL never matches one.
    #[must_use]
    pub fn undeclared_in(&self, action: &ActionConfig) -> Vec<(String, String)> {
        let to = destination(action);
        variables_read_at_delivery(action)
            .into_iter()
            .filter(|(key, variable)| {
                !to.as_ref().is_some_and(|to| {
                    self.0.contains(&(read_as(key).to_string(), variable.clone(), to.clone()))
                })
            })
            .collect()
    }
}

/// The `(key, variable)` pairs `action` reads at delivery that no observer in `declared`
/// reads for the same use and destination.
#[must_use]
pub fn undeclared_variables(
    action: &ActionConfig,
    declared: &[ObserverDefinition],
) -> Vec<(String, String)> {
    DeclaredUses::of_declared(declared).undeclared_in(action)
}

fn is_set(variable: &str) -> bool {
    std::env::var_os(variable).is_some_and(|value| !value.is_empty())
}

/// Check the declared observers' variables before anything is stored or started.
///
/// # Errors
///
/// In production, a `ConfigError` naming every missing variable: the observer, the
/// action, the key and the variable, never a value. In development each one is logged
/// at `WARN` and the boot continues; its deliveries are dead-lettered.
pub fn check_declared_variables(
    declared: &[ObserverDefinition],
    deployment: Deployment,
) -> crate::Result<()> {
    let missing = missing_variables(declared);
    if missing.is_empty() {
        return Ok(());
    }
    if deployment.is_production() {
        let list: Vec<String> = missing.iter().map(|m| format!("  - {m}")).collect();
        return Err(crate::ServerError::ConfigError(format!(
            "a declared observer reads an environment variable that is not set or is \
             empty, so every delivery of its action would be dead-lettered. Set each of \
             these before starting the server:\n{}",
            list.join("\n")
        )));
    }
    for m in &missing {
        tracing::warn!(
            observer = %m.observer,
            action = m.action,
            key = %m.key,
            variable = %m.variable,
            "A declared observer reads an environment variable that is not set or is empty; \
             its deliveries will be dead-lettered"
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests;
