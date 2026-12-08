use misstep::ResultExt as _;

use crate::fs;

const AUDIO_MODULES: &[&str] = &["snd_hda_intel", "snd_ac97_codec"];

#[derive(Default, Debug, Clone, PartialEq, Eq)]
#[must_use]
pub struct Delta {
  pub timeout_seconds:  Option<fs::Setting<u64>>,
  pub reset_controller: Option<fs::Setting<bool>>,
}

fs::impl_delta!(Delta {
  timeout_seconds,
  reset_controller,
});

impl Delta {
  /// Applies power-saving settings to audio modules that expose the controls.
  ///
  /// # Errors
  ///
  /// Returns an error if an existing module parameter cannot be updated.
  pub fn apply(&self) -> misstep::Result<()> {
    for module in AUDIO_MODULES {
      if let Some(timeout) = &self.timeout_seconds {
        timeout.apply(|value| {
          write_if_exists(module, "power_save", &value.to_string())
        })?;
      }
      if let Some(reset) = &self.reset_controller {
        reset.apply(|&value| {
          write_if_exists(
            module,
            "power_save_controller",
            if value { "Y" } else { "N" },
          )
        })?;
      }
    }

    Ok(())
  }
}

fn write_if_exists(
  module: &str,
  parameter: &str,
  value: &str,
) -> misstep::Result<()> {
  let path = format!("/sys/module/{module}/parameters/{parameter}");
  if fs::exists(&path) {
    fs::write(&path, value).with_context(|| {
      format!("failed to set audio module parameter '{path}'")
    })?;
  }

  Ok(())
}
