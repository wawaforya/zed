use gpui::{
    AnyElement, App, Bounds, Context, Empty, EntityId, IntoElement, ParentElement, Pixels, Point,
    Styled, UniformList, UniformListDecoration, Window, div,
};
use std::{cell::Cell, ops::Range, rc::Rc};

#[derive(Default)]
pub struct ListScrollSpace {
    measurements: Rc<Cell<(Pixels, Pixels)>>,
}

impl ListScrollSpace {
    pub fn row_height(&self) -> Option<Pixels> {
        let (_, height) = self.measurements.get();
        (height > Pixels::ZERO).then_some(height)
    }

    pub fn layout<T: 'static>(
        &self,
        entries: usize,
        fraction: f32,
        cx: &Context<T>,
    ) -> ListScrollLayout {
        ListScrollLayout {
            measurements: self.measurements.clone(),
            owner: cx.entity().entity_id(),
            entries,
            fraction,
            blank: Cell::new(None),
        }
    }
}

pub struct ListScrollLayout {
    measurements: Rc<Cell<(Pixels, Pixels)>>,
    owner: EntityId,
    entries: usize,
    fraction: f32,
    blank: Cell<Option<AnyElement>>,
}

impl ListScrollLayout {
    pub fn item_count(&self) -> usize {
        let (viewport, row) = self.measurements.get();
        if self.entries == 0 || row <= Pixels::ZERO {
            return self.entries;
        }
        let rows = viewport / row;
        let extra = (rows * self.fraction).floor().min((rows - 1.).floor());
        self.entries + extra as usize
    }

    pub fn with_blank_area(self, list: UniformList, blank: impl IntoElement) -> AnyElement {
        if self.entries == 0 {
            return div().flex().size_full().child(blank).into_any_element();
        }
        self.blank.set(Some(blank.into_any_element()));
        list.size_full().with_decoration(self).into_any_element()
    }
}

impl UniformListDecoration for ListScrollLayout {
    fn compute(
        &self,
        _: Range<usize>,
        bounds: Bounds<Pixels>,
        scroll_offset: Point<Pixels>,
        item_height: Pixels,
        item_count: usize,
        _: &mut Window,
        cx: &mut App,
    ) -> AnyElement {
        // Only prepaint knows both the measured row and the actual list viewport.
        self.measurements.set((bounds.size.height, item_height));
        if self.item_count() != item_count {
            cx.notify(self.owner);
        }
        let top = item_height * self.entries;
        let height = bounds.size.height - scroll_offset.y - top;
        if height > Pixels::ZERO
            && let Some(blank) = self.blank.take()
        {
            div()
                .flex()
                .relative()
                .left(-scroll_offset.x)
                .top(top)
                .w(bounds.size.width)
                .h(height)
                .child(blank)
                .into_any_element()
        } else {
            Empty.into_any_element()
        }
    }
}
