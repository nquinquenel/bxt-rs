use std::array::from_fn;

use nom::bytes::complete::tag;
use nom::character::complete::{multispace0, newline};
use nom::combinator::{all_consuming, map, opt};
use nom::multi::separated_list0;
use nom::sequence::{delimited, preceded, tuple};
use nom::IResult;

use super::common::{angle_diff, cam_double, cam_float, lerp, ViewInfo};

#[derive(Clone, Copy)]
pub struct ViewInfoCamIO {
    pub viewinfo: ViewInfo,
    pub time: f64,
    pub fov: f32,
}

#[derive(Clone)]
pub struct CamIO {
    pub campaths: Vec<ViewInfoCamIO>,
}

impl CamIO {
    pub fn get_view(&self, time: f64) -> Option<ViewInfoCamIO> {
        if !time.is_finite() || time > self.campaths.last()?.time {
            return None;
        }
        // Parsed timestamps are nondecreasing. Prefer the last key at an exact tie.
        let next = self.campaths.partition_point(|entry| entry.time <= time);
        if next == 0 {
            return self.campaths.first().copied();
        }
        let curr_entry = self.campaths[next - 1];
        if curr_entry.time == time {
            return Some(curr_entry);
        }
        let next_entry = self.campaths[next];
        let target = (time - curr_entry.time) / (next_entry.time - curr_entry.time);

        let new_vieworg = curr_entry
            .viewinfo
            .vieworg
            .lerp(next_entry.viewinfo.vieworg, target as f32);

        let viewangles_diff: [f32; 3] = from_fn(|i| {
            angle_diff(
                // normalize is not what we want as we are in between +/-
                curr_entry.viewinfo.viewangles[i],
                next_entry.viewinfo.viewangles[i],
            )
        });
        let viewangles_diff = glam::Vec3::from(viewangles_diff);
        let new_viewangles = curr_entry.viewinfo.viewangles.lerp(
            curr_entry.viewinfo.viewangles + viewangles_diff,
            target as f32,
        );

        let new_fov = lerp(curr_entry.fov, next_entry.fov, target);

        Some(ViewInfoCamIO {
            viewinfo: ViewInfo {
                vieworg: new_vieworg,
                viewangles: new_viewangles,
            },
            time: curr_entry.time,
            fov: new_fov,
        })
    }
}

fn channel(i: &str) -> IResult<&str, &str> {
    tag("channels time xPosition yPosition zPositon xRotation yRotation zRotation fov")(i)
}

fn header(i: &str) -> IResult<&str, &str> {
    preceded(
        tuple((
            tag("advancedfx Cam"),
            multispace0,
            tag("version 2"), // fixed version
            multispace0,
            channel,
            multispace0,
            tag("DATA"),
        )),
        multispace0,
    )(i)
}

fn cam(i: &str) -> IResult<&str, ViewInfoCamIO> {
    map(
        tuple((
            cam_double, cam_float, cam_float, cam_float, cam_float, cam_float, cam_float, cam_float,
        )),
        |(time, xpos, ypos, zpos, xrot, yrot, zrot, fov)| ViewInfoCamIO {
            time,
            fov,
            viewinfo: ViewInfo {
                vieworg: [xpos, ypos, zpos].into(),
                viewangles: [yrot, zrot, xrot].into(), // be mindful of the flip
            },
        },
    )(i)
}

pub fn read_camio(i: &str) -> IResult<&str, CamIO> {
    nom::combinator::verify(
        map(
            preceded(
                header,
                all_consuming(delimited(
                    opt(multispace0),
                    separated_list0(newline, cam),
                    opt(multispace0),
                )),
            ),
            |campaths| CamIO { campaths },
        ),
        |cam: &CamIO| {
            cam.campaths.iter().all(|e| e.time.is_finite())
                && cam
                    .campaths
                    .windows(2)
                    .all(|pair| pair[0].time <= pair[1].time)
        },
    )(i)
}

#[cfg(test)]
mod test {
    use super::*;

    #[test]
    fn seeks_and_tied_keys() {
        let key = |time, fov| ViewInfoCamIO {
            time,
            fov,
            viewinfo: ViewInfo {
                vieworg: glam::Vec3::ZERO,
                viewangles: glam::Vec3::ZERO,
            },
        };
        let mut path = CamIO {
            campaths: vec![key(1., 60.)],
        };
        assert_eq!(path.get_view(0.5).unwrap().fov, 60.);
        assert_eq!(path.get_view(1.).unwrap().fov, 60.);
        assert!(path.get_view(2.).is_none());
        path.campaths.extend([key(1., 80.), key(2., 100.)]);
        assert_eq!(path.get_view(1.5).unwrap().fov, 90.);
        assert_eq!(path.get_view(1.).unwrap().fov, 80.);
    }

    #[test]
    fn parse_ok() {
        let input = "\
advancedfx Cam
version 2
channels time xPosition yPosition zPositon xRotation yRotation zRotation fov
DATA
0 2443.9453125 2796.3203125 -1898.9375 0 -5.559475421905518 -116.619873046875 90
0.016666699200868607 2443.9453125 2796.3203125 -1898.9375 0 -5.559475421905518 -116.619873046875 90";

        let (remaining, path) = read_camio(input).unwrap();
        assert!(remaining.is_empty());
        assert_eq!(path.campaths.len(), 2);
        assert_eq!(path.campaths[0].fov, 90.);
        assert_eq!(path.campaths[1].time, 0.016666699200868607);
        let tied = input.replace("0.016666699200868607 ", "0 ");
        assert!(read_camio(&tied).is_ok());
        let decreasing = input.replace("0.016666699200868607 ", "-1 ");
        assert!(read_camio(&decreasing).is_err());
    }

    #[test]
    fn parse_no_fov() {
        let input = "\
advancedfx Cam
version 2
channels time xPosition yPosition zPositon xRotation yRotation zRotation fov
DATA
0 2443.9453125 2796.3203125 -1898.9375 0 -5.559475421905518 -116.619873046875 90
0.016666699200868607 2443.9453125 2796.3203125 -1898.9375 0 -5.559475421905518 -116.619873046875";

        let res = read_camio(input);
        assert!(res.is_err())
    }

    #[test]
    fn parse_faulty_header() {
        let input = "\
advancedfx Camio
version 2
channels time xPosition yPosition zPositon xRotation yRotation zRotation fov
DATA
0 2443.9453125 2796.3203125 -1898.9375 0 -5.559475421905518 -116.619873046875 90
0.016666699200868607 2443.9453125 2796.3203125 -1898.9375 0 -5.559475421905518 -116.619873046875 90";

        let res = read_camio(input);
        assert!(res.is_err())
    }

    #[test]
    fn parse_wrong_version() {
        let input = "\
advancedfx Cam
version 24096
channels time xPosition yPosition zPositon xRotation yRotation zRotation fov
DATA
0 2443.9453125 2796.3203125 -1898.9375 0 -5.559475421905518 -116.619873046875 90
0.016666699200868607 2443.9453125 2796.3203125 -1898.9375 0 -5.559475421905518 -116.619873046875 90";

        let res = read_camio(input);
        assert!(res.is_err())
    }
}
