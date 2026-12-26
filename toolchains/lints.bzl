load("@root//:Cargo.toml", cargo = "value")

def workspace_lints(level: str) -> list[str]:
    """The lints that `[workspace.lints]` in Cargo.toml sets to `level`."""
    lints = cargo["workspace"]["lints"]
    return [name for name, value in lints["rust"].items() if value == level] + [
        "clippy::" + name
        for name, value in lints["clippy"].items()
        if value == level
    ]
