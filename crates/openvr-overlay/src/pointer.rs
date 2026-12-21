use crate::Ray;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Cursor {
    pub points: [Option<[u32; 2]>; 2],
    pub hover: Option<usize>,
    pub hand: Option<usize>,
    pub pressed: bool,
}

#[derive(Debug, Default)]
pub struct Pointer {
    // A controller first seen with the trigger down must release before it can click.
    released: [bool; 2],
    capture: Option<(usize, usize, String)>,
}

impl Pointer {
    /// Rays use normalized, top-left coordinates. A hit identifies the slot and its current action.
    pub fn sample<'a>(
        &mut self,
        rays: [Option<Ray>; 2],
        [width, height]: [u32; 2],
        hit: impl Fn([f32; 2]) -> Option<(usize, &'a str)>,
    ) -> (Cursor, Option<usize>) {
        let mut cursor = Cursor::default();
        let mut hits = [None; 2];
        for (i, ray) in rays.iter().enumerate() {
            if let Some([u, v]) = ray.and_then(|r| r.point) {
                let x = u * width as f32;
                let y = v * height as f32;
                cursor.points[i] = Some([x as u32, y as u32]);
                hits[i] = hit([x, y]);
            }
        }
        if self.capture.is_none() {
            for (i, ray) in rays.iter().enumerate() {
                if self.released[i]
                    && ray.is_some_and(|r| r.down)
                    && let Some((index, action)) = hits[i]
                {
                    self.capture = Some((i, index, action.to_owned()));
                    break;
                }
            }
        }
        self.released = rays.map(|ray| ray.is_some_and(|r| !r.down));
        let mut click = None;
        if let Some((hand, index, ref action)) = self.capture {
            cursor.hover = (hits[hand] == Some((index, action.as_str()))).then_some(index);
            cursor.hand = cursor.hover.map(|_| hand);
            cursor.pressed = cursor.hover.is_some() && !self.released[hand];
            if self.released[hand] && cursor.hover.is_some() {
                click = Some(index);
            }
            if !cursor.pressed {
                self.capture = None;
            }
        } else if let Some(hand) = hits.iter().position(Option::is_some) {
            cursor.hand = Some(hand);
            cursor.hover = hits[hand].map(|(index, _)| index);
        }
        (cursor, click)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_replaced_action_cannot_inherit_the_original_press() {
        let mut pointer = Pointer::default();
        let mut sample = |down, action: &'static str| {
            let ray = Ray {
                point: Some([0.8, 0.1]),
                down,
            };
            pointer.sample([None, Some(ray)], [400, 200], |[x, y]| {
                (x > 300.0 && y < 30.0).then_some((1, action))
            })
        };
        assert_eq!(sample(false, "open").0.hover, Some(1));
        assert!(sample(true, "open").0.pressed);
        assert_eq!(sample(false, "close").1, None);
        assert!(sample(true, "close").0.pressed);
        assert_eq!(sample(false, "close").1, Some(1));
    }
}
