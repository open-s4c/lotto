#if !defined(__APPLE__)
    #include <dlfcn.h>
#endif

#include <stdint.h>
#include <stdlib.h>

#include <dice/chains/intercept.h>
#include <dice/interpose.h>
#include <dice/pubsub.h>
#include <lotto/engine/pubsub.h>
#include <lotto/modules/autocept/events.h>

/* The assembly trampolines reserve a fixed stack slot for metadata_t and pass
 * its address to autocept_before/autocept_after. That means autocept currently
 * depends on the exact Dice metadata ABI size.
 *
 * If metadata_t changes, do not just update this assert. You must also:
 * - update the AUTOCEPT_MD_* size/offset constants in the arch asm backends
 * - recheck stack alignment around the helper calls
 * - recheck the metadata bit transport between BEFORE and AFTER
 * - rerun the interposed autocept tests, especially the checker path
 *
 * Keep this build-time guard here so Dice metadata ABI changes fail loudly
 * instead of silently corrupting the autocept stack frame layout.
 */
_Static_assert(sizeof(metadata_t) == 8,
               "autocept asm metadata slot size must match Dice metadata_t");

/* The trampolines drop the caller's return address (and, on x86_64, borrow
 * the callee-saved r15) before calling the real function, and recover both
 * from the AFTER event.  They must therefore survive the call independently
 * of which subscribers run: Dice's reentrancy guard skips CAPTURE_* for calls
 * nested in another intercepted call (e.g. syscall(SYS_futex) inside
 * __cxa_guard_acquire), so the capture-layer copy cannot be relied on.
 * Keep them on a per-thread stack; intercepted calls nest strictly (signal
 * handlers included), so push/pop stays balanced.
 */
#define AUTOCEPT_MAX_DEPTH 64

struct autocept_frame {
    uintptr_t retpc;
    uintptr_t saved_callee;
};

static __thread struct autocept_frame _frames[AUTOCEPT_MAX_DEPTH]
    __attribute__((tls_model("initial-exec")));
static __thread unsigned _depth __attribute__((tls_model("initial-exec")));

void *
autocept_before(struct autocept_call_event *ev, metadata_t *md)
{
    if (_depth >= AUTOCEPT_MAX_DEPTH)
        abort();
    _frames[_depth++] = (struct autocept_frame){
        .retpc        = ev->retpc,
        .saved_callee = ev->saved_callee,
    };

    if (ev->type_id == ANY_EVENT)
        ev->type_id = EVENT_AUTOCEPT_CALL;
    PS_PUBLISH(INTERCEPT_BEFORE, ev->type_id, ev, md);

    if (ev->func == NULL) {
#if defined(__APPLE__)
        return NULL;
#else
        ev->func = real_sym(ev->name, 0);
#endif
    }

    return (void *)ev->func;
}

void
autocept_after(struct autocept_call_event *ev, metadata_t *md)
{
    if (ev->type_id == ANY_EVENT)
        ev->type_id = EVENT_AUTOCEPT_CALL;
    PS_PUBLISH(INTERCEPT_AFTER, ev->type_id, ev, md);

    if (_depth == 0)
        abort();
    struct autocept_frame f = _frames[--_depth];
    ev->retpc        = f.retpc;
    ev->saved_callee = f.saved_callee;
}
