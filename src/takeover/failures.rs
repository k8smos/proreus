//! Undoing a failed run: a step that fails does not stop the others.

use anyhow::{Result, ensure};

/// Collects what failed, so that the remaining steps still run.
#[derive(Default)]
pub struct Failures(Vec<String>);

impl Failures {
    pub fn check(&mut self, what: &str, result: Result<()>) {
        if let Err(error) = result {
            self.add(format!("{what}: {error:#}"));
        }
    }

    pub fn add(&mut self, failure: String) {
        self.0.push(failure);
    }

    pub fn into_result(self) -> Result<()> {
        ensure!(self.0.is_empty(), "\n- {}", self.0.join("\n- "));
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reports_all_failures_together() {
        let mut failures = Failures::default();
        failures.check("first", Err(anyhow::anyhow!("broken")));
        failures.check("second", Ok(()));
        failures.check("third", Err(anyhow::anyhow!("gone")));
        let error = failures.into_result().unwrap_err().to_string();
        assert_eq!(error, "\n- first: broken\n- third: gone");
        assert!(Failures::default().into_result().is_ok());
    }
}
