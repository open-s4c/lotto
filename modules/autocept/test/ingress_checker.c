#include <assert.h>
#include <dice/module.h>
#include <dice/pubsub.h>
#include <dice/self.h>
#include <lotto/modules/autocept/events.h>
#include <lotto/runtime/ingress.h>

struct ingress_state { uintptr_t pc; };
static struct ingress_state state_key;

PS_SUBSCRIBE(CHAIN_INGRESS_BEFORE, EVENT_AUTOCEPT_CALL, {
    const capture_point *cp = EVENT_PAYLOAD(event);
    const struct autocept_call_event *ev = cp->payload;
    struct ingress_state *state = SELF_TLS(md, &state_key);
    assert(cp->pc != 0);
    assert(cp->pc == ev->retpc);
    assert(cp->func == ev->name);
    state->pc = cp->pc;
    return PS_STOP_CHAIN;
})

PS_SUBSCRIBE(CHAIN_INGRESS_AFTER, EVENT_AUTOCEPT_CALL, {
    const capture_point *cp = EVENT_PAYLOAD(event);
    const struct autocept_call_event *ev = cp->payload;
    struct ingress_state *state = SELF_TLS(md, &state_key);
    assert(cp->pc != 0);
    assert(cp->pc == ev->retpc);
    assert(cp->pc == state->pc);
    assert(cp->func == ev->name);
    return PS_STOP_CHAIN;
})
