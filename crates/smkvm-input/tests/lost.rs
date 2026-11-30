//! A backend whose connection has gone for good says so -- also from inside
//! the box a backend chosen at run time arrives in.

use smkvm_input::{Inject, Result};
use smkvm_proto::{Key, MouseButton, Scroll};

/// Injects nothing, and has lost the connection it would inject through.
struct Gone;

impl Inject for Gone {
    fn move_to(&mut self, _: i32, _: i32) -> Result<()> {
        Ok(())
    }
    fn button(&mut self, _: MouseButton, _: bool) -> Result<()> {
        Ok(())
    }
    fn wheel(&mut self, _: Scroll) -> Result<()> {
        Ok(())
    }
    fn key(&mut self, _: Key, _: bool) -> Result<()> {
        Ok(())
    }
    fn flush(&mut self) -> Result<()> {
        Ok(())
    }
    fn lost(&self) -> Option<String> {
        Some("the desktop ended it".into())
    }
}

#[test]
fn a_backend_in_a_box_still_says_its_connection_is_gone() {
    // The box forwards each method by hand, and one it does not forward
    // answers with the trait's default -- here, that nothing was lost.
    let boxed: Box<dyn Inject> = Box::new(Gone);
    assert_eq!(boxed.lost().as_deref(), Some("the desktop ended it"));
}
