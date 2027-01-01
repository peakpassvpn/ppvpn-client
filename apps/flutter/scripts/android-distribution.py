#!/usr/bin/env python3
"""Configure the generated Android runner's Play and website APK flavors."""
import json
import os
from pathlib import Path
import sys
from urllib.parse import urlsplit


SUPPORTED_ABIS = ("arm64-v8a", "x86_64")


def parse_abis(raw):
    spec = raw or "arm64-v8a,x86_64"
    parts = spec.split(",")
    for abi in parts:
        if abi not in SUPPORTED_ABIS:
            raise ValueError(f"unsupported Android ABI in ANDROID_ABIS: {abi!r}")
    return tuple(dict.fromkeys(parts))


def configure(path, site, channel, abis=None):
    abi_literals = ", ".join(json.dumps(abi) for abi in parse_abis(abis))
    feed = ""
    if site and channel:
        parsed = urlsplit(site)
        # Even an empty query or fragment would swallow the appended feed
        # path (#998). Accessing port also checks its syntax and upper bound.
        if (parsed.scheme != "https" or not parsed.hostname or parsed.username is not None
                or parsed.port == 0 or "?" in site or "#" in site or any(c.isspace() for c in site)):
            raise ValueError("APK update site must be an HTTPS base URL without credentials, query or fragment")
        if channel not in ("dev", "stable"):
            raise ValueError("APK release channel must be dev or stable")
        feed = site.rstrip("/") + "/android/" + channel + "/latest.json"
    text = path.read_text()
    marker = "    buildTypes {"
    if text.count(marker) != 1:
        raise ValueError("Android template must have one buildTypes block")
    # The outer string is Kotlin, its contents the Java literal Gradle puts
    # in BuildConfig. Escape Kotlin interpolation as well as JSON quoting.
    literal = json.dumps(json.dumps(feed)).replace("$", "\\$")
    # FlutterPlugin sets defaultConfig.ndk.abiFilters to PLATFORM_ABI_LIST
    # (armeabi-v7a, arm64-v8a, x86_64) when applied; override it here so AGP
    # filters transitive AAR native libraries to the exact ANDROID_ABIS set.
    flavors = '''    defaultConfig {
        ndk {
            abiFilters.clear()
            abiFilters.addAll(listOf(ABI_FILTERS))
        }
    }
    buildFeatures { buildConfig = true }
    flavorDimensions += "distribution"
    productFlavors {
        create("play") {
            dimension = "distribution"
            buildConfigField("String", "PPVPN_UPDATE_FEED", "\\\"\\\"")
        }
        create("apk") {
            dimension = "distribution"
            buildConfigField("String", "PPVPN_UPDATE_FEED", FEED)
        }
    }
'''.replace("ABI_FILTERS", abi_literals).replace("FEED)", literal + ")")
    path.write_text(text.replace(marker, flavors + marker) + '\n'
                    + 'dependencies { implementation("androidx.core:core:1.17.0") }\n')


if __name__ == "__main__":
    configure(Path(sys.argv[1]), os.environ.get("PPVPN_UPDATE_SITE", ""),
              os.environ.get("PPVPN_RELEASE_CHANNEL", ""),
              os.environ.get("ANDROID_ABIS"))
