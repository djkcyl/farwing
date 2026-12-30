use super::*;
#[cfg(feature = "controller")]
mod stamp;
use crate::media::capture::Screen;
use crate::protocol::annotation::{Point, Stroke, Strokes};

#[derive(Default)]
struct Surface {
    renders: usize,
    locked: bool,
    hidden: std::cell::Cell<bool>,
}

impl Overlay for Surface {
    type Session = ();
    fn session() -> Result<Option<()>> {
        Ok(Some(()))
    }
    fn open(_: ()) -> Result<Option<Self>> {
        Ok(Some(Self::default()))
    }
    fn desktop(&self) -> Outcome {
        if self.locked {
            Err(Refusal::Locked)
        } else {
            Ok(())
        }
    }
    fn pump(&self) {}
    fn hide(&self) {
        self.hidden.set(true);
    }
    fn needs_refresh(&self) -> bool {
        false
    }
    fn render(&mut self, _: &Context, _: &Model, selected: Option<i32>) -> Result<()> {
        assert_eq!(selected, Some(2));
        self.renders += 1;
        self.hidden.set(false);
        Ok(())
    }
    fn maintain_visibility(&mut self) -> Result<()> {
        Ok(())
    }
}

fn context() -> Context {
    Context {
        current: 2,
        allowed: true,
        images_allowed: false,
        screens: vec![Screen {
            id: 2,
            device_name: "screen".into(),
            display_name: "A".into(),
            width: 1280,
            height: 720,
            left: 0,
            top: 0,
            primary: true,
            fps: 60,
            hdr: false,
            dpi_scale: None,
            adapter: 7,
            render_adapter: None,
            identity: Some("display-a".into()),
        }],
    }
}

fn stroke(id: u32, screen: i32) -> Stroke {
    Stroke {
        id,
        screen,
        width: 3.0,
        color: 0xffff0000,
        points: vec![Point { x: 0.5, y: 0.25 }],
    }
}

#[test]
fn drawing_batches_keep_their_points_and_replaced_screens_lose_their_ink() -> Result<()> {
    let mut renderer = Renderer::<Surface>::default();
    let cancel = CancellationToken::new();
    let mut ctx = context();
    let draw = Op::Draw(stroke(1, 2));
    assert_eq!(
        renderer.exchange(ctx.clone(), &[&draw], &cancel)?,
        [Err(Refusal::Off)]
    );
    renderer.exchange(ctx.clone(), &[&Op::Show(true)], &cancel)?;
    assert_eq!(
        renderer.exchange(ctx.clone(), &[&draw, &draw], &cancel)?,
        [Ok(()), Ok(())]
    );
    let local = renderer.local.as_ref().unwrap();
    assert_eq!(local.overlay.renders, 2);
    assert_eq!(local.model.strokes[&(2, 1)].points.len(), 2);

    let restore = Op::Restore(Strokes {
        strokes: vec![stroke(2, 2), stroke(3, 9)],
    });
    assert_eq!(
        renderer.exchange(ctx.clone(), &[&restore], &cancel)?,
        [Err(Refusal::Invalid)]
    );
    assert_eq!(renderer.local.as_ref().unwrap().model.strokes.len(), 1);

    ctx.screens[0].display_name = "renamed".into();
    renderer.exchange(ctx.clone(), &[], &cancel)?;
    assert_eq!(renderer.local.as_ref().unwrap().model.strokes.len(), 1);
    ctx.screens[0].identity = Some("display-b".into());
    renderer.exchange(ctx, &[], &cancel)?;
    assert!(renderer.local.as_ref().unwrap().model.strokes.is_empty());
    Ok(())
}

#[test]
fn lock_hides_the_overlay_and_revocation_drops_it() -> Result<()> {
    let mut renderer = Renderer::<Surface>::default();
    let cancel = CancellationToken::new();
    let mut ctx = context();
    let draw = Op::Draw(stroke(1, 2));
    renderer.exchange(ctx.clone(), &[&Op::Show(true)], &cancel)?;
    renderer.local.as_mut().unwrap().overlay.locked = true;
    assert_eq!(
        renderer.exchange(ctx.clone(), &[&draw], &cancel)?,
        [Err(Refusal::Locked)]
    );
    assert!(renderer.local.as_ref().unwrap().overlay.hidden.get());
    ctx.allowed = false;
    assert_eq!(
        renderer.exchange(ctx.clone(), &[&draw], &cancel)?,
        [Err(Refusal::NotAllowed)]
    );
    assert!(renderer.local.is_none());
    ctx.allowed = true;
    assert_eq!(
        renderer.exchange(ctx, &[&draw], &cancel)?,
        [Err(Refusal::Off)]
    );
    Ok(())
}
