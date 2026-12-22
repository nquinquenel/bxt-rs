use std::array::from_fn;

use nom::bytes::complete::{tag, take_until};
use nom::character::complete::{multispace0, newline, space0, u32};
use nom::combinator::{all_consuming, map, opt};
use nom::multi::separated_list0;
use nom::sequence::{delimited, preceded, tuple};
use nom::IResult;

use super::common::{cam_double, cam_float, ViewInfo};
use crate::modules::campath::common::angle_diff;

#[derive(Clone, Copy)]
pub struct BvhHeader {
    pub frames: usize,
    pub frametime: f64,
}

#[derive(Clone)]
pub struct Bvh {
    pub header: BvhHeader,
    pub campaths: Vec<ViewInfo>,
}

impl Bvh {
    pub fn get_view(&self, time: f64) -> Option<ViewInfo> {
        let dt = self.header.frametime;
        if !time.is_finite() || !dt.is_finite() || dt <= 0. {
            return None;
        }
        let position = time.max(0.) / dt;
        let index = position.floor() as usize;
        let curr_entry = *self.campaths.get(index)?;
        let Some(next_entry) = self.campaths.get(index + 1) else {
            // Display the final sample for its full frame.
            return Some(curr_entry);
        };
        let target = position.fract();

        let new_vieworg = curr_entry.vieworg.lerp(next_entry.vieworg, target as f32);

        let viewangles_diff: [f32; 3] = from_fn(|i| {
            angle_diff(
                // normalize is not what we want as we are in between +/-
                curr_entry.viewangles[i],
                next_entry.viewangles[i],
            )
        });
        let viewangles_diff = glam::Vec3::from(viewangles_diff);
        let new_viewangles = curr_entry
            .viewangles
            .lerp(curr_entry.viewangles + viewangles_diff, target as f32);

        Some(ViewInfo {
            vieworg: new_vieworg,
            viewangles: new_viewangles,
        })
    }
}

fn channel(i: &str) -> IResult<&str, &str> {
    tag("CHANNELS 6 Xposition Yposition Zposition Zrotation Xrotation Yrotation")(i)
}

fn frames(i: &str) -> IResult<&str, u32> {
    preceded(tuple((tag("Frames:"), space0)), u32)(i)
}

fn frametime(i: &str) -> IResult<&str, f64> {
    preceded(tuple((tag("Frame Time:"), space0)), cam_double)(i)
}

fn header(i: &str) -> IResult<&str, BvhHeader> {
    map(
        preceded(
            tuple((
                tag("HIERARCHY"),
                newline,
                take_until("{"),           // skip root name
                take_until("CHANNELS 6 "), // skip offset
                channel,                   // verify channel
                take_until("MOTION"),      // eh
                take_until("Frames:"),
            )),
            tuple((frames, preceded(newline, frametime))),
        ),
        |(frames, frametime)| BvhHeader {
            frames: frames as usize,
            frametime,
        },
    )(i)
}

fn cam(i: &str) -> IResult<&str, ViewInfo> {
    map(
        tuple((
            cam_float, cam_float, cam_float, cam_float, cam_float, cam_float,
        )), // parameters appear in the order of CHANNELS 6 specified in channel()
        |(ypos, zpos, xpos, zrot, xrot, yrot)| ViewInfo {
            vieworg: [-xpos, -ypos, zpos].into(), // HLAE does this
            viewangles: [-xrot, yrot, -zrot].into(),
        },
    )(i)
}

pub fn read_bvh(i: &str) -> IResult<&str, Bvh> {
    nom::combinator::verify(
        map(
            tuple((
                header,
                preceded(
                    newline,
                    all_consuming(delimited(
                        opt(multispace0),
                        separated_list0(newline, cam),
                        opt(multispace0),
                    )),
                ),
            )),
            |(header, campaths)| {
                // Older exporters can leave a stale count. Playback is bounded by the rows we read.
                if header.frames != campaths.len() {
                    warn!(
                        "BVH declares {} frames but contains {} samples",
                        header.frames,
                        campaths.len()
                    );
                }
                Bvh { header, campaths }
            },
        ),
        |b: &Bvh| b.header.frametime.is_finite() && b.header.frametime > 0.,
    )(i)
}

#[cfg(test)]
mod test {
    use super::*;

    #[test]
    fn parse_ok() {
        let input = "\
HIERARCHY
ROOT MdtCam
{
	OFFSET 0.00 0.00 0.00
	CHANNELS 6 Xposition Yposition Zposition Zrotation Xrotation Yrotation
	End Site
	{
		OFFSET 0.00 0.00 -1.00
	}
}
MOTION
Frames: 2
Frame Time: 0.041667
-2796.320343 -1898.937416 -2443.945312 -0.000002 5.559472 -116.619866
-3161.070251 3701.062393 1584.867191 0.000000 -15.507801 7.794800";

        let (_, bvh) = read_bvh(input).unwrap();
        assert_eq!(bvh.campaths.len(), 2);
        for count in ["1", "3"] {
            let input = input.replace("Frames: 2", &format!("Frames: {count}"));
            let (_, path) = read_bvh(&input).unwrap();
            assert!(path.get_view(path.header.frametime).is_some());
            assert!(path.get_view(2. * path.header.frametime).is_none());
        }
        assert!(read_bvh(&input.replace("0.041667", "0")).is_err());
    }

    #[test]
    fn exact_and_fractional_frames() {
        let bvh = Bvh {
            header: BvhHeader {
                frames: 3,
                frametime: 1.,
            },
            campaths: [0., 10., 20.]
                .map(|x| ViewInfo {
                    vieworg: glam::Vec3::splat(x),
                    viewangles: glam::Vec3::ZERO,
                })
                .into(),
        };
        for (t, x) in [
            (-1., 0.),
            (0., 0.),
            (0.5, 5.),
            (1., 10.),
            (1.5, 15.),
            (2., 20.),
        ] {
            assert_eq!(bvh.get_view(t).unwrap().vieworg.x, x);
        }
        assert!(bvh.get_view(3.).is_none());
    }
}
