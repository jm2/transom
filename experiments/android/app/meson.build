# The meson project Pixiewood builds for each experimental app. It builds nothing of
# its own: GTK (and libadwaita) come from Pixiewood's wraps, the app is a Rust crate
# built by cargo-build.sh, and prebuilt native libraries (FreeRDP, OpenSSL) are
# installed next to it so they end up in the APK.
project('transom-android-explore', 'c', meson_version: '>= 1.9')

deps = [dependency('gtk4')]
if get_option('adwaita')
  deps += dependency('libadwaita-1')
endif

# Links GTK (and libadwaita), so Cargo, which links against the same libraries
# through their -uninstalled.pc files, only runs once they exist.
anchor = shared_library('cargo-anchor', 'anchor.c', dependencies: deps)

triples = {
  'aarch64': 'aarch64-linux-android',
  'x86_64': 'x86_64-linux-android',
}
target = get_option('app_target')
custom_target(target,
  output: 'lib' + target + '.so',
  command: [
    find_program('cargo-build.sh'),
    triples[host_machine.cpu_family()],
    get_option('cargo_manifest'),
    get_option('cargo_package'),
    get_option('cargo_bin'),
    meson.project_build_root(),
    get_option('native_prefix'),
    '@OUTPUT@',
  ],
  depends: anchor,
  build_always_stale: true,
  console: true,
  install: true,
  install_dir: get_option('libdir'),
  install_tag: 'runtime',
)

# Prebuilt native libraries for this ABI (FreeRDP, WinPR, OpenSSL, ...).
native_prefix = get_option('native_prefix')
if native_prefix != ''
  abi = {'aarch64': 'arm64-v8a', 'x86_64': 'x86_64'}[host_machine.cpu_family()]
  libs = run_command('sh', '-c',
    'ls "$1"/lib/*.so 2>/dev/null', 'sh', native_prefix / abi,
    check: false).stdout().strip().split('\n')
  foreach l : libs
    if l != ''
      install_data(l, install_dir: get_option('libdir'), install_tag: 'runtime')
    endif
  endforeach
endif
