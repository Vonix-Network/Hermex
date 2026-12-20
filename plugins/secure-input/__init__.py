"""Secure Input plugin entrypoint marker for the Hermex (Rust) port.

The Hermex binary runs no Python: this path satisfies the port's manifest entrypoint contract
(``transport: in_process`` / ``entrypoint: __init__.py``) so ``hermes plugins inspect`` and
``PluginLifecycle`` accept the package. The implementation is native Rust, compiled into the
binary: ``src/secure_input.rs`` (store, tools, argument substitution, result scrubbing) with the
Desktop form on the gateway's ``secret`` server request and the Discord form in
``src/platforms/discord.rs``.
"""

NATIVE_IMPLEMENTATION = "src/secure_input.rs"
PLUGIN_ID = "secure-input"
