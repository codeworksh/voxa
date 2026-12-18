"""Check workspace dependency centralization and inference feature graphs."""
import copy
import json
import pathlib
import re
import subprocess

root = pathlib.Path(__file__).resolve().parents[1]


def parse_manifest(text):
    """Parse the Cargo.toml subset used here when tomllib is unavailable.

    macOS ships Python 3.9 as /usr/bin/python3, before tomllib was added.
    """
    try:
        import tomllib
    except ModuleNotFoundError:
        tomllib = None
    if tomllib is not None:
        return tomllib.loads(text)

    def split_top(value, separator=","):
        parts, start, quote, depth = [], 0, None, 0
        for index, char in enumerate(value):
            if quote:
                if char == quote and (index == 0 or value[index - 1] != "\\"):
                    quote = None
                continue
            if char in "\"'":
                quote = char
            elif char in "[{(":
                depth += 1
            elif char in "]})":
                depth -= 1
            elif char == separator and depth == 0:
                parts.append(value[start:index].strip())
                start = index + 1
        parts.append(value[start:].strip())
        return [part for part in parts if part]

    def split_key(key):
        return [unquote(part.strip()) for part in split_top(key, ".")]

    def unquote(value):
        if len(value) >= 2 and value[0] == value[-1] and value[0] == '"':
            return json.loads(value)
        if len(value) >= 2 and value[0] == value[-1] and value[0] == "'":
            return value[1:-1]
        return value

    def strip_comment(line):
        quote, index = None, 0
        while index < len(line):
            char = line[index]
            if quote:
                if char == quote and line[index - 1] != "\\":
                    quote = None
            elif char in "\"'":
                quote = char
            elif char == "#":
                return line[:index]
            index += 1
        return line

    def parse_value(value):
        if value.startswith("["):
            return [parse_value(part) for part in split_top(value[1:-1])]
        if value.startswith("{"):
            result = {}
            for part in split_top(value[1:-1]):
                key, _, item = part.partition("=")
                result[split_key(key.strip())[-1]] = parse_value(item.strip())
            return result
        if value.startswith('"'):
            return unquote(value)
        if value.startswith("'"):
            return value[1:-1]
        if value == "true":
            return True
        if value == "false":
            return False
        return int(value) if value.isdigit() else value

    data, table = {}, None
    lines = iter(text.splitlines())
    for raw in lines:
        line = strip_comment(raw).strip()
        if not line:
            continue
        if line.startswith("[[") and line.endswith("]]"):
            parent = data
            keys = split_key(line[2:-2])
            for key in keys[:-1]:
                parent = parent.setdefault(key, {})
            table = {}
            parent.setdefault(keys[-1], []).append(table)
        elif line.startswith("[") and line.endswith("]"):
            table = data
            for key in split_key(line[1:-1]):
                table = table.setdefault(key, {})
        else:
            key, _, value = line.partition("=")
            # The explicit workspace member list can span several lines.
            if value.strip().startswith("["):
                while not value.rstrip().endswith("]"):
                    value += " " + strip_comment(next(lines)).strip()
            table[split_key(key)[-1]] = parse_value(value.strip())
    return data


manifest = parse_manifest((root / "Cargo.toml").read_text())

# Keep required members listed explicitly. Future crates must be added by hand,
# never through a glob that could silently include scratch directories.
REQUIRED_MEMBERS = {
    "crates/voxa-core",
    "crates/voxa-platform",
    "crates/voxa-platform-macos",
    "crates/voxa-platform-linux",
    "crates/voxa-platform-windows",
    "crates/voxa-speech",
    "crates/voxa-speech-protocol",
    "crates/voxa-speech-transport",
}
SHARED = {
    "voxa-speech-protocol",
    "anyhow",
    "async-channel",
    "cc",
    "gpui",
    "httparse",
    "icu_normalizer",
    "raw-window-handle",
    "regex",
    "serde",
    "serde_json",
    "sha2",
    "transcribe-cpp",
    "voxa-core",
    "voxa-platform",
    "voxa-platform-macos",
}
ROOT_DEPS = SHARED - {"voxa-speech-protocol", "voxa-platform", "voxa-platform-macos", "cc", "gpui", "raw-window-handle", "transcribe-cpp"}
MACOS_DEPS = {"voxa-platform-macos", "gpui", "raw-window-handle", "transcribe-cpp"}
PLATFORM_LIBRARIES = {
    "ashpd",
    "calloop",
    "calloop-wayland-source",
    "cuda",
    "hip",
    "rocm",
    "vulkan",
    "wayland",
    "wayland-backend",
    "wayland-client",
    "wayland-sys",
    "windows",
    "windows-capture",
    "windows-core",
    "windows-sys",
    "winapi",
    "winreg",
    "x11",
    "x11-dl",
    "x11rb",
    "xcb",
    "xkbcommon",
    "zbus",
}
INVERSE_METAL = "transcribe-cpp feature \"metal\""


def validate(data):
    workspace = data["workspace"]
    members = workspace["members"]
    assert isinstance(members, list) and members, f"missing workspace members: {members!r}"
    assert all(
        isinstance(member, str)
        and member
        and not any(character in member for character in "*?[")
        for member in members
    ), f"workspace members must be explicit paths: {members!r}"
    assert len(members) == len(set(members)), f"duplicate workspace members: {members!r}"
    missing = REQUIRED_MEMBERS - set(members)
    assert not missing, f"missing workspace members: {sorted(missing)}"
    assert workspace["default-members"] == ["."]
    assert workspace["resolver"] == "3"

    deps = workspace["dependencies"]
    assert set(deps) == SHARED, f"unexpected workspace dependencies: {sorted(set(deps) ^ SHARED)}"
    transcription = deps["transcribe-cpp"]
    assert transcription["version"] == "0.6"
    assert transcription["default-features"] is False
    assert "features" not in transcription
    assert deps["voxa-core"] == {"path": "crates/voxa-core"}
    assert deps["gpui"] == {"version": "0.2.2", "features": ["runtime_shaders"]}
    assert deps["icu_normalizer"] == {
        "version": "2",
        "default-features": False,
        "features": ["compiled_data"],
    }
    assert deps["serde"] == {"version": "1", "features": ["derive"]}

    package = data["package"]
    assert package["name"] == "voxa"
    for name in ROOT_DEPS:
        assert data["dependencies"].get(name) == {"workspace": True}, name

    macos = data["target"]['cfg(target_os = "macos")']["dependencies"]
    assert set(macos) == MACOS_DEPS, f"unexpected macOS dependencies: {sorted(macos)}"
    for name in MACOS_DEPS - {"transcribe-cpp"}:
        assert macos[name] == {"workspace": True}, name
    assert macos["transcribe-cpp"] == {"workspace": True, "optional": True}
    assert data["build-dependencies"] == {"cc": {"workspace": True}}

    features = data["features"]
    assert features["default"] == ["inference-metal"]
    assert features["inference"] == ["dep:transcribe-cpp"]
    assert features["inference-metal"] == ["inference", "transcribe-cpp/metal"]
    assert features["inference-cpu"] == ["inference"]
    assert "transcribe-cpp/metal" not in features["inference-cpu"]
    assert "inference-metal" not in features["inference-cpu"]

    # src/main.rs imports transcribe_cpp directly. Gate the binary so omitting
    # inference skips the target rather than failing on unresolved imports.
    bins = {binary["name"]: binary for binary in data.get("bin", [])}
    legacy = bins.get("voxa")
    assert legacy is not None, "missing explicit voxa binary target"
    assert legacy["path"] == "src/main.rs"
    required = legacy.get("required-features", [])
    assert "inference" in required, f"voxa binary must require inference: {required!r}"
    assert set(required) <= set(features), f"unknown required features: {required!r}"


def reject(mutate):
    data = copy.deepcopy(manifest)
    mutate(data)
    try:
        validate(data)
    except AssertionError:
        return
    raise AssertionError("invalid manifest was accepted")


validate(manifest)

# Additional explicit members must remain allowed as the workspace grows.
future = copy.deepcopy(manifest)
future["workspace"]["members"].append("crates/voxa-extra")
validate(future)

reject(lambda data: data["workspace"].update(members=["crates/*"]))
reject(
    lambda data: data["workspace"].update(
        members=[member for member in data["workspace"]["members"] if member != "crates/voxa-core"]
    )
)
reject(lambda data: data["workspace"]["dependencies"]["transcribe-cpp"].update({"default-features": True}))
reject(lambda data: data["features"]["inference-cpu"].append("transcribe-cpp/metal"))
reject(lambda data: data["features"]["inference-metal"].remove("inference"))
reject(lambda data: data["dependencies"].update(anyhow={"version": "1"}))
reject(lambda data: data["target"]['cfg(target_os = "macos")']["dependencies"].update(gpui={"version": "0.2.2"}))
reject(lambda data: data["bin"][0].pop("required-features"))
reject(lambda data: data["bin"][0].update({"required-features": ["inference-cpu"]}))


def tree(*args):
    result = subprocess.run(
        ["cargo", "tree", "--locked", "--offline", *args],
        cwd=root,
        capture_output=True,
        text=True,
        timeout=120,
    )
    assert result.returncode == 0, f"cargo tree {args}: {result.stderr}"
    return result.stdout


PACKAGE = re.compile(r"^([A-Za-z0-9_.-]+) v\d", re.MULTILINE)


def packages(output):
    return set(PACKAGE.findall(output))


def has_feature(output, package, feature):
    pattern = rf'^{re.escape(package)} feature "{re.escape(feature)}"'
    return re.search(pattern, output, re.MULTILINE) is not None


def graph(crate, target, *flags):
    output = tree(
        "-p",
        crate,
        "--target",
        target,
        *flags,
        "-e",
        "normal",
        "--prefix",
        "none",
    )
    return packages(output)


def inverse_features(package, target, *flags):
    return tree(
        "-p",
        "voxa",
        "--target",
        target,
        *flags,
        "-e",
        "features",
        "--prefix",
        "none",
        "-i",
        package,
    )


core = tree("-p", "voxa-core", "-e", "normal", "--prefix", "none")
assert packages(core) == {
    "voxa-core", "regex", "regex-automata", "regex-syntax", "aho-corasick", "memchr"
}, core

protocol = packages(tree("-p", "voxa-speech-protocol", "-e", "normal", "--prefix", "none"))
transport = packages(tree("-p", "voxa-speech-transport", "-e", "normal", "--prefix", "none"))
assert transport == protocol | {"voxa-speech-transport"}, transport

for crate in ("voxa-platform", "voxa-speech"):
    output = tree("-p", crate, "-e", "normal", "--prefix", "none")
    assert packages(output) == {crate}, output

for os in ("linux", "macos", "windows"):
    adapter = "voxa-platform-" + os
    assert packages(tree("-p", adapter, "-e", "normal", "--prefix", "none")) == {adapter, "voxa-platform"}

macos = "aarch64-apple-darwin"
macos_default = graph("voxa", macos)
assert MACOS_DEPS <= macos_default, f"missing macOS dependencies: {sorted(MACOS_DEPS - macos_default)}"
assert not (PLATFORM_LIBRARIES & macos_default), f"unexpected libraries: {sorted(PLATFORM_LIBRARIES & macos_default)}"

# Cargo prints forwarded features on the inverse graph, not in the forward
# feature list. Check both inference modes explicitly.
macos_default_inverse = inverse_features("transcribe-cpp", macos)
assert has_feature(macos_default_inverse, "voxa", "inference")
assert has_feature(macos_default_inverse, "voxa", "inference-metal")
assert has_feature(macos_default_inverse, "transcribe-cpp", "metal")
assert not has_feature(macos_default_inverse, "voxa", "inference-cpu")

macos_cpu = graph("voxa", macos, "--no-default-features", "--features", "inference-cpu")
assert "transcribe-cpp" in macos_cpu
assert not (PLATFORM_LIBRARIES & macos_cpu), f"unexpected libraries: {sorted(PLATFORM_LIBRARIES & macos_cpu)}"
macos_cpu_inverse = inverse_features(
    "transcribe-cpp", macos, "--no-default-features", "--features", "inference-cpu"
)
assert has_feature(macos_cpu_inverse, "voxa", "inference")
assert has_feature(macos_cpu_inverse, "voxa", "inference-cpu")
assert not has_feature(macos_cpu_inverse, "voxa", "inference-metal")
assert not has_feature(macos_cpu_inverse, "transcribe-cpp", "metal")
assert INVERSE_METAL not in macos_cpu_inverse

macos_none = graph("voxa", macos, "--no-default-features")
assert MACOS_DEPS - {"transcribe-cpp"} <= macos_none
assert "transcribe-cpp" not in macos_none
assert not (PLATFORM_LIBRARIES & macos_none), f"unexpected libraries: {sorted(PLATFORM_LIBRARIES & macos_none)}"

for target in ("x86_64-unknown-linux-gnu", "x86_64-pc-windows-msvc"):
    for flags in (
        (),
        ("--no-default-features", "--features", "inference-cpu"),
        ("--no-default-features",),
    ):
        output = graph("voxa", target, *flags)
        for name in MACOS_DEPS:
            assert name not in output, f"unexpected {name} for {target} {' '.join(flags)}"
        assert not (PLATFORM_LIBRARIES & output), (
            f"unexpected libraries for {target} {' '.join(flags)}: {sorted(PLATFORM_LIBRARIES & output)}"
        )

print("dependencies: ok")
