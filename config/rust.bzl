# For the `incremental_enabled` attribute of our own crates. As with Cargo, only
# debug builds are incremental.
INCREMENTAL = select({
    "//config:build_mode[debug]": True,
    "//config:build_mode[release]": False,
})
