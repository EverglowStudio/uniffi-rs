#!/usr/bin/env bash
# Assemble a temporary, self-signed ARM64 debug app with the prebuilt JNA bindings.
set -euo pipefail
src=$(cd "$(dirname "$0")" && pwd)
bindings=$1 lib=$2 example=$3 package=$4
bt="${ANDROID_HOME:?}/build-tools/35.0.0"
api="$ANDROID_HOME/platforms/android-35/android.jar"
stdlib="${KOTLIN_HOME:?}/lib"
d8=(java -cp "$ANDROID_HOME/cmdline-tools/latest/lib/r8-classpath.jar" com.android.tools.r8.D8)
unzip -p "${JNA_AAR:?}" classes.jar > jna.jar
unzip -p "$JNA_AAR" jni/arm64-v8a/libjnidispatch.so > libjnidispatch.so
kotlinc -Werror -jvm-target 1.8 -cp "$api:jna.jar:${COROUTINES_JAR:?}" \
    "$bindings" "$src/MainActivity.kt" "$example" -d host.jar
"${d8[@]}" --release --min-api 23 --thread-count 1 --lib "$api" --lib "${JAVA_HOME:?}" \
    --output dex.zip host.jar jna.jar "$COROUTINES_JAR" "$stdlib/kotlin-stdlib.jar" "$stdlib/annotations-13.0.jar"
"$bt/aapt2" link -I "$api" --manifest "$src/AndroidManifest.xml" \
    --rename-manifest-package "$package" -o host.apk
python3 - "$lib" <<'PY'
import sys
import zipfile
from pathlib import Path
lib = Path(sys.argv[1])
with zipfile.ZipFile("host.apk", "a", compression=zipfile.ZIP_DEFLATED) as apk:
    with zipfile.ZipFile("dex.zip") as dex:
        for name in dex.namelist():
            if name.endswith(".dex"):
                apk.writestr(name, dex.read(name))
    for path in [lib, Path("libjnidispatch.so")]:
        apk.write(path, "lib/arm64-v8a/" + path.name)
PY
"$bt/zipalign" -f -P 16 4 host.apk aligned.apk
export EXAMPLE_PASSWORD
EXAMPLE_PASSWORD=$(openssl rand -hex 16)
keytool -genkeypair -alias example -keystore example.p12 -storepass:env EXAMPLE_PASSWORD \
    -keyalg RSA -keysize 2048 -validity 2 -dname "CN=Local Example" -noprompt
"$bt/apksigner" sign --ks example.p12 --ks-pass env:EXAMPLE_PASSWORD --out example.apk aligned.apk
"$bt/apksigner" verify example.apk
"$bt/zipalign" -c -P 16 4 example.apk
