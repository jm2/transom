// SPDX-License-Identifier: GPL-3.0-or-later
// Does the GLES driver give texture memory back? No GTK here: each frame makes a few
// 256x256 textures the way GTK's GL renderer does, draws them, and deletes them either
// straight away, some frames later, or after the GPU is idle. Prints the kgsl
// (Adreno) memory mapped into this process. Run from `adb shell`; see ../README.md.
// Formats: rgba; bgra, which is what GTK uses for TransomView's B8G8R8X8 tiles; and r8,
// which is what it uses for the planes of I420 video.
#include <EGL/egl.h>
#include <GLES3/gl3.h>
#include <GLES2/gl2ext.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>

enum { W = 1272, H = 2400, T = 256, PER_FRAME = 4, KEEP = 16 };

static long kgsl_kb(void) {
  FILE *f = fopen("/proc/self/smaps", "r");
  char line[512]; long sum = 0, v; int in = 0;
  while (f && fgets(line, sizeof line, f)) {
    if (strchr(line, '-') && strchr(line, ':') && !strstr(line, " kB")) in = strstr(line, "kgsl") != NULL;
    else if (in && sscanf(line, "Rss: %ld kB", &v) == 1) sum += v;
  }
  if (f) fclose(f);
  return sum;
}
static GLuint shader(GLenum t, const char *s) {
  GLuint sh = glCreateShader(t); glShaderSource(sh, 1, &s, NULL); glCompileShader(sh); return sh;
}
int main(int argc, char **argv) {
  const char *mode = argc > 1 ? argv[1] : "now";
  int frames = argc > 2 ? atoi(argv[2]) : 600;
  const char *fmt = argc > 3 ? argv[3] : "bgra";
  int r8 = !strcmp(fmt, "r8"), bgra = !strcmp(fmt, "bgra"), bpp = r8 ? 1 : 4;
  if (!r8 && !bgra && strcmp(fmt, "rgba")) return 2;
  GLenum internal = r8 ? GL_R8 : bgra ? GL_BGRA_EXT : GL_RGBA8, format = r8 ? GL_RED : bgra ? GL_BGRA_EXT : GL_RGBA;
  // now: delete right after drawing. N: delete N frames later. finish: glFinish, then delete.
  // reuse: never delete, upload into the same textures.
  int finish = !strcmp(mode, "finish"), reuse = !strcmp(mode, "reuse");
  int later = (finish || reuse || !strcmp(mode, "now")) ? 0 : atoi(mode);
  if (later >= KEEP) return 2;
  EGLDisplay d = eglGetDisplay(EGL_DEFAULT_DISPLAY); eglInitialize(d, NULL, NULL);
  EGLint ca[] = {EGL_RENDERABLE_TYPE, EGL_OPENGL_ES2_BIT, EGL_SURFACE_TYPE, EGL_PBUFFER_BIT, EGL_NONE}, n = 0;
  EGLConfig c; eglChooseConfig(d, ca, &c, 1, &n);
  EGLint xa[] = {EGL_CONTEXT_CLIENT_VERSION, 3, EGL_NONE}, pa[] = {EGL_WIDTH, 16, EGL_HEIGHT, 16, EGL_NONE};
  EGLContext x = eglCreateContext(d, c, EGL_NO_CONTEXT, xa);
  if (!n || !eglMakeCurrent(d, eglCreatePbufferSurface(d, c, pa), eglGetCurrentSurface(EGL_READ), x))
    if (!eglMakeCurrent(d, EGL_NO_SURFACE, EGL_NO_SURFACE, x)) { printf("no context: 0x%x\n", eglGetError()); return 1; }
  if (strcmp(mode, "info") == 0) { printf("%s | %s\n", glGetString(GL_RENDERER), glGetString(GL_VERSION)); return 0; }
  GLuint p = glCreateProgram(), fb, target, vao;
  glAttachShader(p, shader(GL_VERTEX_SHADER, "#version 300 es\nuniform vec4 r; out vec2 uv; void main(){ vec2 q=vec2(gl_VertexID&1,gl_VertexID>>1); uv=q; gl_Position=vec4(r.xy+q*r.zw,0,1);} "));
  glAttachShader(p, shader(GL_FRAGMENT_SHADER, "#version 300 es\nprecision highp float; uniform sampler2D t; in vec2 uv; out vec4 o; void main(){ o=texture(t,uv);} "));
  glLinkProgram(p); glUseProgram(p); glGenVertexArrays(1, &vao); glBindVertexArray(vao);
  glGenTextures(1, &target); glBindTexture(GL_TEXTURE_2D, target); glTexStorage2D(GL_TEXTURE_2D, 1, GL_RGBA8, W, H);
  glGenFramebuffers(1, &fb); glBindFramebuffer(GL_FRAMEBUFFER, fb);
  glFramebufferTexture2D(GL_FRAMEBUFFER, GL_COLOR_ATTACHMENT0, GL_TEXTURE_2D, target, 0); glViewport(0, 0, W, H);
  unsigned char *px = malloc(T * T * 4);
  GLuint ring[KEEP][PER_FRAME]; memset(ring, 0, sizeof ring);
  GLsync sync[4] = {0};
  long start = 0;
  for (int f = 0; f < frames; f++) {
    memset(px, f, T * T * 4);
    GLuint *t = ring[reuse ? 0 : f % KEEP];
    for (int i = 0; i < PER_FRAME; i++) {
      int fresh = !t[i];
      if (fresh) glGenTextures(1, &t[i]);
      glBindTexture(GL_TEXTURE_2D, t[i]);
      if (fresh) {
        glTexParameteri(GL_TEXTURE_2D, GL_TEXTURE_MIN_FILTER, GL_LINEAR);
        glTexParameteri(GL_TEXTURE_2D, GL_TEXTURE_MAG_FILTER, GL_LINEAR);
        glTexImage2D(GL_TEXTURE_2D, 0, internal, T, T, 0, format, GL_UNSIGNED_BYTE, NULL);
      }
      glTexSubImage2D(GL_TEXTURE_2D, 0, 0, 0, T, T, format, GL_UNSIGNED_BYTE, px);
      glUniform4f(glGetUniformLocation(p, "r"), -1 + i * .4f, -1, .4f, .2f);
      glDrawArrays(GL_TRIANGLE_STRIP, 0, 4);
    }
    // As GTK does: at most four frames in flight, each with a fence.
    GLsync *s = &sync[f % 4];
    if (*s) { glClientWaitSync(*s, GL_SYNC_FLUSH_COMMANDS_BIT, ~0ull); glDeleteSync(*s); }
    *s = glFenceSync(GL_SYNC_GPU_COMMANDS_COMPLETE, 0); glFlush();
    if (finish) glFinish();
    if (!reuse && f >= later) {
      GLuint *old = ring[(f - later) % KEEP];
      glDeleteTextures(PER_FRAME, old); memset(old, 0, sizeof ring[0]);
    }
    if (f == 30) start = kgsl_kb();
    usleep(8000);
  }
  long end = kgsl_kb(); glFinish(); sleep(2); glFlush();
  printf("%-4s %-7s %d frames: kgsl %ld MB after 30 frames, %ld MB at the end, %ld MB 2 s after glFinish (uploaded %d MB), GL error 0x%x\n",
         fmt, mode, frames, start / 1024, end / 1024, kgsl_kb() / 1024, frames * PER_FRAME * bpp / 16, glGetError());
}
