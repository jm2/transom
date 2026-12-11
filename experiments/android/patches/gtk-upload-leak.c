/* Shows a new GdkMemoryTexture every frame and prints this process's GPU memory.
 * gcc upload-leak.c -o upload-leak $(pkg-config --cflags --libs gtk4)
 * GSK_RENDERER=gl ./upload-leak
 */
#include <gtk/gtk.h>

#define SIZE 512

static gboolean
new_texture (GtkWidget *picture, GdkFrameClock *clock, gpointer data)
{
  static guchar shade;
  guchar *pixels = g_malloc (SIZE * SIZE * 4);
  GBytes *bytes;
  GdkTexture *texture;

  memset (pixels, shade++, SIZE * SIZE * 4);
  bytes = g_bytes_new_take (pixels, SIZE * SIZE * 4);
  texture = gdk_memory_texture_new (SIZE, SIZE, GDK_MEMORY_B8G8R8X8, bytes, SIZE * 4);
  gtk_picture_set_paintable (GTK_PICTURE (picture), GDK_PAINTABLE (texture));
  g_object_unref (texture);
  g_bytes_unref (bytes);

  return G_SOURCE_CONTINUE;
}

static gboolean
print_memory (gpointer data)
{
  static int seconds;

  seconds += 5;
  g_print ("%d s: ", seconds);
  /* DRM counters; several fds can belong to the same client, so take the largest. */
  if (system ("cat /proc/$PPID/fdinfo/* 2>/dev/null | awk '/^drm-total-/ {if ($2>m[$1]) m[$1]=$2} END {for (k in m) s+=m[k]; printf \"%d MB of GPU memory\\n\", s/1024}'") != 0)
    g_print ("no fdinfo\n");

  return G_SOURCE_CONTINUE;
}

static void
activate (GtkApplication *app)
{
  GtkWidget *window = gtk_application_window_new (app);
  GtkWidget *picture = gtk_picture_new ();

  gtk_window_set_default_size (GTK_WINDOW (window), SIZE, SIZE);
  gtk_window_set_child (GTK_WINDOW (window), picture);
  gtk_widget_add_tick_callback (picture, new_texture, NULL, NULL);
  g_timeout_add_seconds (5, print_memory, NULL);
  gtk_window_present (GTK_WINDOW (window));
  g_print ("GTK %u.%u.%u, %s\n", gtk_get_major_version (), gtk_get_minor_version (), gtk_get_micro_version (),
           G_OBJECT_TYPE_NAME (gtk_native_get_renderer (GTK_NATIVE (window))));
}

int
main (int argc, char **argv)
{
  GtkApplication *app = gtk_application_new (NULL, G_APPLICATION_DEFAULT_FLAGS);
  g_signal_connect (app, "activate", G_CALLBACK (activate), NULL);
  return g_application_run (G_APPLICATION (app), argc, argv);
}
