/* Exists only so meson links GTK before cargo-build.sh runs (see meson.build). */
#include <gtk/gtk.h>

int transom_android_cargo_anchor (void);

int
transom_android_cargo_anchor (void)
{
  return GTK_MAJOR_VERSION;
}
