// SPDX-License-Identifier: GPL-3.0-or-later
// scripts/check-macos-bundle.sh runs this in place of transom-bin, through the bundle's
// launcher (so with its environment), usually with Homebrew's prefix moved aside. It
// checks that OpenSSL, WinPR and GIO use the bundle's files: OpenSSL's configuration,
// CA certificates and legacy provider (MD4 and RC4, for NTLM), and GIO's modules; and
// that every library loaded is the bundle's or the system's.
//
//   bundle-check LIBCRYPTO LIBWINPR LIBGIO   (file names in Contents/Frameworks)
#include <dlfcn.h>
#include <limits.h>
#include <mach-o/dyld.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

static int failures;
static char contents[PATH_MAX]; // the bundle's Contents directory, resolved

static void check(int ok, const char *what) {
    printf("%s: %s\n", ok ? "ok" : "FAIL", what);
    if (!ok)
        failures++;
}

static void *lib(const char *name) {
    char path[PATH_MAX];
    snprintf(path, sizeof path, "@executable_path/../Frameworks/%s", name);
    void *h = dlopen(path, RTLD_NOW | RTLD_GLOBAL);
    if (!h) {
        fprintf(stderr, "bundle-check: %s\n", dlerror());
        exit(2);
    }
    return h;
}

static void *sym(void *h, const char *name) {
    void *p = dlsym(h, name);
    if (!p) {
        fprintf(stderr, "bundle-check: no %s: %s\n", name, dlerror());
        exit(2);
    }
    return p;
}

// Whether PATH, resolved, is inside the bundle.
static int in_bundle(const char *path) {
    char real[PATH_MAX];
    size_t n = strlen(contents);
    if (!path || !realpath(path, real))
        return 0;
    return strncmp(real, contents, n) == 0 && real[n] == '/';
}

static void env_in_bundle(const char *name) {
    const char *v = getenv(name);
    char what[256];
    snprintf(what, sizeof what, "%s is in the bundle (%s)", name, v ? v : "unset");
    // A directory the bundle doesn't ship (SSL_CERT_DIR, GIO_MODULE_DIR: none are
    // bundled) can't be resolved: check the nearest parent that exists.
    char path[PATH_MAX];
    snprintf(path, sizeof path, "%s", v && v[0] == '/' ? v : "");
    int ok = 0;
    for (int up = 0; path[0] && up < 4 && !ok; up++) {
        char real[PATH_MAX];
        if (realpath(path, real)) {
            ok = in_bundle(path);
            break;
        }
        char *slash = strrchr(path, '/');
        if (!slash || slash == path)
            break;
        *slash = 0;
    }
    check(ok, what);
}

int main(int argc, char **argv) {
    if (argc != 4) {
        fprintf(stderr, "usage: %s LIBCRYPTO LIBWINPR LIBGIO\n", argv[0]);
        return 2;
    }
    char exe[PATH_MAX];
    uint32_t size = sizeof exe;
    if (_NSGetExecutablePath(exe, &size) != 0 || !realpath(exe, contents))
        return 2;
    *strrchr(contents, '/') = 0; // .../Contents/MacOS
    *strrchr(contents, '/') = 0; // .../Contents
    void *crypto = lib(argv[1]), *winpr = lib(argv[2]), *gio = lib(argv[3]);

    env_in_bundle("OPENSSL_CONF");
    env_in_bundle("OPENSSL_MODULES");
    env_in_bundle("SSL_CERT_FILE");
    env_in_bundle("SSL_CERT_DIR");
    env_in_bundle("GIO_MODULE_DIR");

    // A configuration file can load any library: it must be the bundle's.
    char *(*conf_file)(void) = sym(crypto, "CONF_get1_default_config_file");
    check(in_bundle(conf_file()), "OpenSSL's configuration file is the bundle's");

    // WinPR's OpenSSL setup, as FreeRDP runs it: loads the configuration, then the
    // legacy and default providers.
    int (*initialize_ssl)(uint32_t) = sym(winpr, "winpr_InitializeSSL");
    check(initialize_ssl(0), "winpr_InitializeSSL succeeds");
    int (*available)(void *, const char *) = sym(crypto, "OSSL_PROVIDER_available");
    check(available(NULL, "legacy") == 1, "OpenSSL's legacy provider is loaded");
    check(available(NULL, "default") == 1, "OpenSSL's default provider is loaded");
    void *(*md_fetch)(void *, const char *, const char *) = sym(crypto, "EVP_MD_fetch");
    void *(*cipher_fetch)(void *, const char *, const char *) = sym(crypto, "EVP_CIPHER_fetch");
    check(md_fetch(NULL, "MD4", NULL) != NULL, "MD4 is available (NTLM)");
    check(cipher_fetch(NULL, "RC4", NULL) != NULL, "RC4 is available (NTLM)");

    // CA certificates: what FreeRDP's certificate check loads (X509_STORE_set_default_paths).
    void *(*store_new)(void) = sym(crypto, "X509_STORE_new");
    int (*default_paths)(void *) = sym(crypto, "X509_STORE_set_default_paths");
    void *(*objects)(void *) = dlsym(crypto, "X509_STORE_get1_objects");
    if (!objects)
        objects = sym(crypto, "X509_STORE_get0_objects");
    int (*sk_num)(const void *) = sym(crypto, "OPENSSL_sk_num");
    void *store = store_new();
    int n = store && default_paths(store) == 1 ? sk_num(objects(store)) : -1;
    char what[128];
    snprintf(what, sizeof what, "OpenSSL loads the bundled CA certificates (%d)", n);
    check(n >= 100, what);

    // GIO's modules: loading the TLS backend scans GIO_MODULE_DIR (none are bundled).
    void *(*tls_backend)(void) = sym(gio, "g_tls_backend_get_default");
    check(tls_backend() != NULL, "GIO starts (and has scanned its module directory)");

    // Where WinPR reads system-wide settings from: compiled in, not redirectable.
    char *(*config_path)(int, const char *) = dlsym(winpr, "winpr_GetConfigFilePath");
    if (config_path) {
        char *p = config_path(1, NULL);
        printf("note: WinPR's system configuration directory (compiled in): %s\n", p ? p : "none");
    }

    int legacy = 0, stray = 0;
    for (uint32_t i = 0; i < _dyld_image_count(); i++) {
        const char *name = _dyld_get_image_name(i);
        if (in_bundle(name)) {
            legacy |= strstr(name, "/ossl-modules/legacy.dylib") != NULL;
            continue;
        }
        // The system's libraries live in the shared cache (no file to resolve).
        if (strncmp(name, "/usr/lib/", 9) == 0 || strncmp(name, "/System/", 8) == 0)
            continue;
        printf("    loaded from outside the bundle: %s\n", name);
        stray = 1;
    }
    check(legacy, "the legacy provider loaded is the bundle's");
    check(!stray, "every library loaded is the bundle's or the system's");
    return failures ? 1 : 0;
}
