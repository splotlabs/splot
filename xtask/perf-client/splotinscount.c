/* SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0 */
/* SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com> */

/*
 * Counts the instructions that the main executable runs, for
 * `cargo xtask perf`. Each basic block of the executable adds its
 * instruction count to a thread-local counter. Only the final addition
 * per thread needs a lock. Blocks of shared libraries are not counted,
 * because glibc selects its string functions per CPU. At exit the client
 * prints "Instrumentation results: N instructions executed".
 */

#include "dr_api.h"
#include "drmgr.h"
#include "drx.h"

static app_pc exe_start;
static int counter_slot;
static int64 global_count;

static void
thread_init(void *drcontext)
{
    int64 *count = dr_thread_alloc(drcontext, sizeof(*count));
    if (count == NULL || !drmgr_set_tls_field(drcontext, counter_slot, count))
        dr_abort();
    *count = 0;
}

static void
thread_exit(void *drcontext)
{
    int64 *count = drmgr_get_tls_field(drcontext, counter_slot);
    dr_atomic_add64_return_sum(&global_count, *count);
    dr_thread_free(drcontext, count, sizeof(*count));
}

static dr_emit_flags_t
event_bb_analysis(void *drcontext, void *tag, instrlist_t *bb, bool for_trace,
                  bool translating, void **user_data)
{
    uint num_instrs = 0;
    module_data_t *mod = dr_lookup_module(dr_fragment_app_pc(tag));
    bool from_exe = mod == NULL || mod->start == exe_start;
    if (mod != NULL)
        dr_free_module_data(mod);
    if (from_exe) {
        for (instr_t *instr = instrlist_first_app(bb); instr != NULL;
             instr = instr_get_next_app(instr))
            num_instrs++;
    }
    *user_data = (void *)(ptr_uint_t)num_instrs;
    return DR_EMIT_DEFAULT;
}

static dr_emit_flags_t
event_app_instruction(void *drcontext, void *tag, instrlist_t *bb, instr_t *instr,
                      bool for_trace, bool translating, void *user_data)
{
    uint num_instrs = (uint)(ptr_uint_t)user_data;
    drmgr_disable_auto_predication(drcontext, bb);
    if (num_instrs == 0 || !drmgr_is_first_instr(drcontext, instr))
        return DR_EMIT_DEFAULT;
    /* The private code cache binds this address to the executing thread. */
    int64 *count = drmgr_get_tls_field(drcontext, counter_slot);
    if (!drx_insert_counter_update(drcontext, bb, instr, SPILL_SLOT_MAX + 1,
                                   count, (int)num_instrs, DRX_COUNTER_64BIT))
        dr_abort();
    return DR_EMIT_DEFAULT;
}

static void
event_exit(void)
{
    dr_printf("Instrumentation results: %llu instructions executed\n",
              (unsigned long long)global_count);
    drmgr_unregister_tls_field(counter_slot);
    drx_exit();
    drmgr_exit();
}

DR_EXPORT void
dr_client_main(client_id_t id, int argc, const char *argv[])
{
    dr_set_client_name("splot perf instruction counter",
                       "https://github.com/splotlabs/splot");
    if (!dr_using_all_private_caches() || !drmgr_init() || !drx_init())
        dr_abort();
    counter_slot = drmgr_register_tls_field();
    if (counter_slot < 0 || !drmgr_register_thread_init_event(thread_init) ||
        !drmgr_register_thread_exit_event(thread_exit))
        dr_abort();
    module_data_t *exe = dr_get_main_module();
    if (exe != NULL) {
        exe_start = exe->start;
        dr_free_module_data(exe);
    }
    dr_register_exit_event(event_exit);
    if (!drmgr_register_bb_instrumentation_event(event_bb_analysis,
                                                 event_app_instruction, NULL))
        dr_abort();
}
