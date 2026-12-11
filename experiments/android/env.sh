# Source this. Paths shared by the host and the build container.
# ANDROID_EXPLORE holds the SDK, NDK, rustup, cargo and every build tree.
: "${ANDROID_EXPLORE:?set ANDROID_EXPLORE to a scratch directory under /var/tmp}"
export ANDROID_HOME="$ANDROID_EXPLORE/sdk"
export ANDROID_SDK_ROOT="$ANDROID_HOME"
export NDK_VERSION="${NDK_VERSION:-30.0.16248370}"
export ANDROID_NDK_HOME="$ANDROID_HOME/ndk/$NDK_VERSION"
export RUSTUP_HOME="$ANDROID_EXPLORE/rustup"
export CARGO_HOME="$ANDROID_EXPLORE/cargo"
export GRADLE_USER_HOME="$ANDROID_EXPLORE/gradle"
# Where AGP keeps the debug signing key and its settings. Without these it uses Java's
# user.home, which in the container is the working directory (the checkout).
export ANDROID_USER_HOME="$ANDROID_EXPLORE/home/.android"
export JAVA_TOOL_OPTIONS="-Duser.home=$ANDROID_EXPLORE/home"
export PATH="$CARGO_HOME/bin:$ANDROID_HOME/cmdline-tools/latest/bin:$ANDROID_HOME/platform-tools:$ANDROID_HOME/emulator:$PATH"
export PIXIEWOOD="$ANDROID_EXPLORE/pixiewood/pixiewood"
