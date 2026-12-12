//! Android programs can only use the Termux helpers inside a Termux environment.

use std::{env, path::Path};

pub(crate) fn is_termux() -> bool {
    cfg!(target_os = "android")
        && (env::var_os("TERMUX_VERSION").is_some_and(|value| !value.is_empty())
            || env::var_os("PREFIX")
                .is_some_and(|prefix| Path::new(&prefix).ends_with("com.termux/files/usr")))
}
