#include "lotto/base/reason.h"
#ifndef DISABLE_EXECINFO
    #include <execinfo.h>
    #include <stdint.h>
    #include <unwind.h>
#endif
#include <signal.h>
#include <stdbool.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>

#include <dice/self.h>
#include <lotto/base/record.h>
#include <lotto/base/task_id.h>
#include <lotto/runtime/ingress.h>
#include <lotto/runtime/runtime.h>
#include <lotto/sys/logger.h>
#include <lotto/sys/real.h>
#include <lotto/sys/string.h>
#include <lotto/sys/unistd.h>
#include <lotto/util/casts.h>
#include <vsync/atomic.h>
#include <vsync/atomic/dispatch.h>

#define LOTTO_HANDLE_ASSERT

#if defined(__linux__)
    #define line_int unsigned int
#else
    #define line_int int
#endif


REAL_DECL(void, __assert_fail, const char *assertion, const char *file,
          line_int line, const char *function);

#define BACKTRACE_DEPTH 50

#if !defined(QLOTTO_ENABLED) && !defined(DISABLE_EXECINFO)
// Signal handlers below print a backtrace.  glibc's backtrace() dlopens
// libgcc_s (and mallocs) on first use, which deadlocks when the fault hit
// malloc/free with the arena lock held (e.g. a double free in the SUT), and
// warming it up at init perturbs Dice/Lotto initialization or the recorded
// execution.  The runtime links libgcc_s directly, so unwind with it here:
// no lazy loading, no allocation.
struct _bt_state {
    void **array;
    int size;
    int max;
};

static _Unwind_Reason_Code
_bt_collect(struct _Unwind_Context *ctx, void *arg)
{
    struct _bt_state *st = (struct _bt_state *)arg;
    uintptr_t ip         = _Unwind_GetIP(ctx);
    if (ip == 0)
        return _URC_END_OF_STACK;
    if (st->size >= st->max)
        return _URC_END_OF_STACK;
    st->array[st->size++] = (void *)ip;
    return _URC_NO_REASON;
}
#endif

static void
_backtrace_print()
{
#if !defined(QLOTTO_ENABLED)
    #ifndef DISABLE_EXECINFO
    void *array[BACKTRACE_DEPTH];
    struct _bt_state st = {.array = array, .size = 0, .max = BACKTRACE_DEPTH};

    // get void*'s for all entries on the stack
    _Unwind_Backtrace(_bt_collect, &st);

    // print out all the frames to stderr
    backtrace_symbols_fd(array, st.size, logger_fd());
    #endif
#endif
}

#define SIGHANLDER_FD 2

static void
_write_uint64(int fd, uint64_t n)
{
    do {
        char digit = CAST_TYPE(char, '0' + n % 10);
        if (write(fd, &digit, 1) < 0) {
            return;
        }
        n /= 10;
    } while (n > 0);
}

static void
_handle(reason_t user_reason, reason_t runtime_reason)
{
    capture_point cp = {0};
    reason_t reason  = user_reason;

    mediator_t *m = mediator_get(self_md(), false);
    if (m) {
        cp.id  = m->id;
        reason = mediator_in_capture(m) ? runtime_reason : user_reason;
        sys_write(SIGHANLDER_FD, "[", 1);
        _write_uint64(SIGHANLDER_FD, cp.id);
        sys_write(SIGHANLDER_FD, "]", 1);
        sys_write(SIGHANLDER_FD, " ", 1);
        const char *str_reason = reason_str(reason);
        sys_write(SIGHANLDER_FD, str_reason, sys_strlen(str_reason));
        sys_write(SIGHANLDER_FD, "\n", 1);
    }
    _backtrace_print();

    lotto_exit(&cp, reason);
}

static void
_handle_sigint(int sig, siginfo_t *si, void *arg)
{
    _handle(REASON_SIGINT, REASON_RUNTIME_SIGINT);
}

static void
_handle_segfault(int sig, siginfo_t *si, void *arg)
{
    if (si->si_code == SEGV_ACCERR)
        _handle(REASON_SEGV_ACCERR, REASON_RUNTIME_SEGV_ACCERR);
    else
        _handle(REASON_SEGFAULT, REASON_RUNTIME_SEGFAULT);
}

static void
_handle_sigabrt(int sig, siginfo_t *si, void *arg)
{
    _handle(REASON_SIGABRT, REASON_RUNTIME_SIGABRT);
}

static void
_handle_sigterm(int sig, siginfo_t *si, void *arg)
{
    _handle(REASON_SIGTERM, REASON_RUNTIME_SIGTERM);
}

static void
_handle_sigkill(int sig, siginfo_t *si, void *arg)
{
    _handle(REASON_SIGKILL, REASON_RUNTIME_SIGKILL);
}

static void
_set_handler(int sig, void (*handle)(int, siginfo_t *, void *))
{
    struct sigaction action;
    sys_memset(&action, 0, sizeof(struct sigaction));
    action.sa_flags     = SA_SIGINFO;
    action.sa_sigaction = handle;
    sigaction(sig, &action, NULL);
}

void
sighandler_init()
{
    _set_handler(SIGSEGV, _handle_segfault);
    _set_handler(SIGINT, _handle_sigint);
    _set_handler(SIGABRT, _handle_sigabrt);
    _set_handler(SIGTERM, _handle_sigterm);
    _set_handler(SIGKILL, _handle_sigkill);
    // block SIGTTOU and SIGTTIN
    sigset_t signal_set;
    sigemptyset(&signal_set);
    sigaddset(&signal_set, SIGTTIN);
    sigaddset(&signal_set, SIGTTOU);
    sigprocmask(SIG_BLOCK, &signal_set, NULL);
}

#ifdef LOTTO_HANDLE_ASSERT
static vatomic32_t _handling;
NORETURN void
__assert_fail(const char *assertion, const char *file, line_int line,
              const char *function)
{
    if (vatomic_xchg(&_handling, 1))
        REAL(__assert_fail, assertion, file, line, function);

    struct metadata *md = self_md();
    thread_id tid       = self_id(md);
    logger_println("[%lu] assert failed %s(): %s:%u: %s\n", tid, function, file,
                   (unsigned int)line, assertion);

    _backtrace_print();

    capture_point cp = {.id = tid};
    lotto_exit(&cp, REASON_ASSERT_FAIL);
}

#endif
