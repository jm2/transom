/* Start-up shim linked into the app library (see cargo-build.sh). Runs as a
 * constructor when GTK's runtime dlopens the library, before main().
 *
 * 1. stdout and stderr go to /dev/null on Android, so Rust's eprintln! and tracing
 *    output would be lost: send them to logcat, line by line (tag "rust-stdio").
 * 2. GTK's runtime sets the XDG config and data directories (through GLib, not the
 *    environment) but not HOME or XDG_CACHE_HOME, so fontconfig has no writable
 *    cache directory and rescans the system fonts on every launch (several seconds
 *    before the first frame). Point both at the app's private storage:
 *    HOME=/data/user/<user>/<package>, XDG_CACHE_HOME=.../<package>/cache.
 *    Not .../files: GTK's runtime empties that directory whenever the APK's assets
 *    change (SystemFilesystem.java), which is every Pixiewood build.
 * 3. For experiments: KEY=VALUE lines in $HOME/startup.env are set in the
 *    environment (WLOG_LEVEL, RUST_LOG, GSK_RENDERER, GDK_DEBUG, ...); an app has no
 *    other way to get an environment from adb. Write the file with run-as. */
#include <android/log.h>
#include <pthread.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>

static int pipe_fds[2];

static void *
forward (void *unused)
{
  char buf[4096];
  size_t used = 0;
  ssize_t n;
  (void) unused;
  while ((n = read (pipe_fds[0], buf + used, sizeof buf - 1 - used)) > 0)
    {
      used += (size_t) n;
      char *start = buf, *nl;
      while ((nl = memchr (start, '\n', used - (size_t) (start - buf))) != NULL)
        {
          *nl = '\0';
          __android_log_write (ANDROID_LOG_INFO, "rust-stdio", start);
          start = nl + 1;
        }
      used -= (size_t) (start - buf);
      memmove (buf, start, used);
      if (used == sizeof buf - 1)
        {
          buf[used] = '\0';
          __android_log_write (ANDROID_LOG_INFO, "rust-stdio", buf);
          used = 0;
        }
    }
  return NULL;
}

static void
set_private_dirs (void)
{
  char pkg[256] = { 0 }, dir[512];
  FILE *f = fopen ("/proc/self/cmdline", "re");
  if (!f)
    return;
  size_t n = fread (pkg, 1, sizeof pkg - 1, f);
  fclose (f);
  if (n == 0)
    return;
  pkg[strcspn (pkg, ":")] = '\0'; /* "pkg:service" processes */
  unsigned user = (unsigned) getuid () / 100000;

  snprintf (dir, sizeof dir, "/data/user/%u/%s", user, pkg);
  if (getenv ("HOME") == NULL && access (dir, W_OK) == 0)
    setenv ("HOME", dir, 0);
  snprintf (dir, sizeof dir, "/data/user/%u/%s/cache", user, pkg);
  if (getenv ("XDG_CACHE_HOME") == NULL && access (dir, W_OK) == 0)
    setenv ("XDG_CACHE_HOME", dir, 0);
  char line[512];
  snprintf (dir, sizeof dir, "%s/startup.env", getenv ("HOME") ? getenv ("HOME") : "/nonexistent");
  if ((f = fopen (dir, "re")) != NULL)
    {
      while (fgets (line, sizeof line, f))
        {
          line[strcspn (line, "\r\n")] = '\0';
          char *eq = strchr (line, '=');
          if (line[0] == '#' || eq == NULL || eq == line)
            continue;
          *eq = '\0';
          setenv (line, eq + 1, 1);
          __android_log_print (ANDROID_LOG_INFO, "rust-stdio", "startup: %s=%s", line, eq + 1);
        }
      fclose (f);
    }
  __android_log_print (ANDROID_LOG_INFO, "rust-stdio", "startup: HOME=%s XDG_CACHE_HOME=%s",
                       getenv ("HOME") ? getenv ("HOME") : "(unset)",
                       getenv ("XDG_CACHE_HOME") ? getenv ("XDG_CACHE_HOME") : "(unset)");
}

__attribute__ ((constructor)) static void
android_startup (void)
{
  pthread_t thread;
  set_private_dirs ();
  if (pipe (pipe_fds) != 0)
    return;
  setvbuf (stdout, NULL, _IOLBF, 0);
  dup2 (pipe_fds[1], STDOUT_FILENO);
  dup2 (pipe_fds[1], STDERR_FILENO);
  if (pthread_create (&thread, NULL, forward, NULL) == 0)
    pthread_detach (thread);
}
