/* Indicative spike for remediation R11: can a non-render-group ssh user prove the EGL stack loads? */
#include <dlfcn.h>
#include <stdio.h>
#include <string.h>
typedef void *(*gpa_t)(const char *);
typedef const char *(*qs_t)(void *, int);
typedef unsigned (*qd_t)(int, void **, int *);
typedef const char *(*qds_t)(void *, int);
typedef void *(*gpd_t)(unsigned, void *, const long *);
typedef unsigned (*init_t)(void *, int *, int *);
typedef unsigned (*bind_t)(unsigned);
typedef void *(*cc_t)(void *, void *, void *, const int *);
#define EGL_EXTENSIONS 0x3055
#define EGL_PLATFORM_DEVICE_EXT 0x313F
#define EGL_OPENGL_ES_API 0x30A0
int main(void) {
  void *h = dlopen("libEGL.so.1", RTLD_LAZY | RTLD_LOCAL);
  if (!h) { printf("tier1 FAIL dlopen: %s\n", dlerror()); return 1; }
  printf("tier1 ok\n");
  gpa_t gpa = (gpa_t)dlsym(h, "eglGetProcAddress");
  qs_t qs = (qs_t)gpa("eglQueryString");
  const char *ce = qs(NULL, EGL_EXTENSIONS);
  int gbm = ce && (strstr(ce, "EGL_KHR_platform_gbm") || strstr(ce, "EGL_MESA_platform_gbm"));
  int devq = ce && strstr(ce, "EGL_EXT_device_enumeration") && strstr(ce, "EGL_EXT_platform_device");
  printf("tier2 %s (client ext: %s)\n", gbm ? "ok" : "FAIL", ce ? ce : "(null)");
  if (!devq) { printf("tier3 skip: no device enumeration\n"); return gbm ? 0 : 1; }
  qd_t qd = (qd_t)gpa("eglQueryDevicesEXT");
  qds_t qds = (qds_t)gpa("eglQueryDeviceStringEXT");
  gpd_t gpd = (gpd_t)gpa("eglGetPlatformDisplayEXT");
  init_t ini = (init_t)gpa("eglInitialize");
  bind_t bind = (bind_t)gpa("eglBindAPI");
  cc_t cc = (cc_t)gpa("eglCreateContext");
  void *devs[16]; int n = 0;
  qd(16, devs, &n);
  printf("devices: %d\n", n);
  for (int i = 0; i < n; i++) {
    const char *de = qds(devs[i], EGL_EXTENSIONS);
    int sw = de && strstr(de, "EGL_MESA_device_software");
    void *dpy = gpd(EGL_PLATFORM_DEVICE_EXT, devs[i], NULL);
    int maj = 0, min = 0;
    unsigned ok = dpy && ini(dpy, &maj, &min);
    void *ctx = NULL;
    if (ok) { bind(EGL_OPENGL_ES_API); int attr[] = {0x3098, 2, 0x3038}; ctx = cc(dpy, NULL, NULL, attr); }
    printf("  dev%d software=%d init=%u egl=%d.%d context=%s ext=%s\n", i, sw, ok, maj, min, ctx ? "ok" : "none", de ? de : "");
  }
  return gbm ? 0 : 1;
}
