//! Methods without pixels: events, semaphores, notifiers and reports.

use super::*;

fn event(rig: &mut Rig, method: u32, data: u32) -> Option<Event> {
    rig.engine.method(&mut rig.ctx, method, data, &mut rig.mem)
}

#[test]
fn a_no_operation_with_data_traps_as_the_drivers_software_method() {
    let mut rig = Rig::new();
    let ran = rig.engine.run(&mut rig.ctx, NO_OPERATION, Order::Fixed, &[0, 7, 0], &mut rig.mem);
    let trap = Trap { cause: Cause::Notification, method: 0x100, data: 7 };
    assert_eq!(ran, Ran { taken: 2, event: Some(Event::Trap(trap)) });
}

#[test]
fn flip_stall_waits_until_the_shown_buffer_moves_on() {
    let mut rig = Rig::new();
    rig.many(SET_FLIP_READ, &[0, 1, 2]);
    assert_eq!(event(&mut rig, FLIP_STALL, 0), None);
    rig.m(FLIP_INCREMENT_WRITE, 0);
    assert_eq!(event(&mut rig, FLIP_STALL, 0), Some(Event::FlipStall));
    rig.ctx.flip.advance_read();
    assert_eq!(event(&mut rig, FLIP_STALL, 0), None);
}

#[test]
fn semaphores_and_notifiers_are_written_by_poll() {
    let mut rig = Rig::new();
    rig.m(SET_SEMAPHORE_OFFSET, 0x40);
    rig.m(BACK_END_WRITE_SEMAPHORE_RELEASE, 0x1234);
    rig.m(NOTIFY, 1);
    assert!(rig.engine.busy());
    assert_eq!(rig.system(0x40), 0);
    assert_eq!(rig.engine.sync(&mut rig.mem), 1);
    assert!(!rig.engine.busy());
    assert_eq!(rig.system(0x40), 0x1234);
    assert_ne!(rig.system(0), 0);
}

#[test]
fn a_report_beyond_its_object_is_a_protection_error() {
    let mut rig = Rig::new();
    rig.m(SET_CONTEXT_DMA_REPORT, DMA_SMALL);
    let trap = Trap { cause: Cause::ProtectionError, method: GET_REPORT, data: 0x0100_0000 };
    assert_eq!(event(&mut rig, GET_REPORT, 0x0100_0000), Some(Event::Trap(trap)));
}

#[test]
fn reports_count_the_pixels_that_pass_the_depth_test() {
    on_both(0, |rig| {
        rig.clear(0, 0xffff_ff00);
        rig.m(SET_DEPTH_TEST_ENABLE, 1);
        rig.m(SET_ZPASS_PIXEL_COUNT_ENABLE, 1);
        rig.m(CLEAR_REPORT_VALUE, 1);
        rig.rect([0.0, 0.0, 8.0, 8.0], 100.0, 1.0);
        rig.m(GET_REPORT, 0x0100_0000);
        rig.rect([4.0, 0.0, 12.0, 8.0], 200.0, 1.0);
        rig.m(GET_REPORT, 0x0100_0010);
        rig.m(CLEAR_REPORT_VALUE, 1);
        rig.m(GET_REPORT, 0x0100_0020);
        rig.engine.sync(&mut rig.mem);
        assert_eq!([rig.system(8), rig.system(0x18), rig.system(0x28)], [64, 96, 0]);
    });
}

#[test]
fn a_snapshot_between_begin_and_end_finishes_the_primitive() {
    let mut rig = Rig::new();
    rig.color([1.0; 4]);
    rig.begin(prim::TRIANGLES);
    rig.vertex(0.0, 0.0, 0.0);
    rig.vertex(8.0, 0.0, 0.0);
    rig.ctx = snapshot::round_trip(&rig.ctx);
    rig.vertex(0.0, 8.0, 0.0);
    rig.end();
    assert_eq!(rig.pixel(1, 1), !0);
}
