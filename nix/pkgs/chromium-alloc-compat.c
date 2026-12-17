/* Chromium 159's allocator shim interposes malloc, calloc, realloc, free,
 * memalign, aligned_alloc, posix_memalign and malloc_usable_size, but not the
 * C23 sized-deallocation entry points glibc 2.43 added: free_sized and
 * free_aligned_sized. Libraries built against glibc 2.43+ (glib 2.90 and its
 * relatives) call those symbols. The main executable does not define them, so
 * symbol resolution falls through to a preloaded allocator (mimalloc or
 * hardened_malloc), whose free_sized implementation expects its own
 * allocation -- a different allocator from the one Chromium's own malloc/free
 * provide. This shim is preloaded ahead of the task allocator and forwards both
 * entry points to free(), which resolves to Chromium's own free shim first.
 */
#include <stddef.h>
#include <stdlib.h>

__attribute__((visibility("default")))
void free_sized(void *ptr, size_t size) {
    (void)size;
    free(ptr);
}

__attribute__((visibility("default")))
void free_aligned_sized(void *ptr, size_t alignment, size_t size) {
    (void)alignment;
    (void)size;
    free(ptr);
}
