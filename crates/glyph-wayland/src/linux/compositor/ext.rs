//! Small protocol extensions: viewporter, fractional scale, cursor shape, server-side decoration.
use super::*;

impl Compositor {
    pub(crate) fn ext_request(
        &mut self,
        core: &mut Core,
        c: ClientId,
        o: ObjRef,
        op: u16,
        a: &[Value],
    ) -> Result<(), Fatal> {
        match o.iface.name {
            "wp_viewporter" => {
                if op == wp_viewporter::REQ_GET_VIEWPORT {
                    let (id, surf) = (a[0].as_uint(), a[1].as_uint());
                    let Some(s) = self.surface((c, surf)) else {
                        return Ok(());
                    };
                    if s.viewport_obj.is_some() {
                        return Err(Fatal::new(
                            o.id,
                            wp_viewporter::ERROR_VIEWPORT_EXISTS,
                            "surface already has a viewport",
                        ));
                    }
                    s.viewport_obj = Some(id);
                    self.objs.insert((c, id), Obj::Viewport { surface: surf });
                }
            }
            "wp_viewport" => {
                let Some(Obj::Viewport { surface }) = self.objs.get(&(c, o.id)) else {
                    return Ok(());
                };
                let surf = *surface;
                let Some(s) = self.surface((c, surf)) else {
                    if op == wp_viewport::REQ_DESTROY {
                        return Ok(());
                    }
                    return Err(Fatal::new(
                        o.id,
                        wp_viewport::ERROR_NO_SURFACE,
                        "the surface is gone",
                    ));
                };
                match op {
                    wp_viewport::REQ_SET_SOURCE => {
                        let v: Vec<f64> = a[0..4].iter().map(|x| x.as_f64()).collect();
                        if v.iter().all(|&x| x == -1.0) {
                            s.pending_viewport().src = None;
                        } else if v[0] < 0.0 || v[1] < 0.0 || v[2] <= 0.0 || v[3] <= 0.0 {
                            return Err(Fatal::new(
                                o.id,
                                wp_viewport::ERROR_BAD_VALUE,
                                "bad source rectangle",
                            ));
                        } else {
                            s.pending_viewport().src = Some((v[0], v[1], v[2], v[3]));
                        }
                    }
                    wp_viewport::REQ_SET_DESTINATION => {
                        let (w, h) = (a[0].as_int(), a[1].as_int());
                        if (w, h) == (-1, -1) {
                            s.pending_viewport().dst = None;
                        } else if w <= 0 || h <= 0 {
                            return Err(Fatal::new(
                                o.id,
                                wp_viewport::ERROR_BAD_VALUE,
                                "bad destination size",
                            ));
                        } else {
                            s.pending_viewport().dst = Some((w, h));
                        }
                    }
                    _ => {}
                }
            }
            "wp_fractional_scale_manager_v1" => {
                if op == wp_fractional_scale_manager_v1::REQ_GET_FRACTIONAL_SCALE {
                    let id = a[0].as_uint();
                    self.objs.insert((c, id), Obj::FractionalScale);
                    self.fractional.push((c, id));
                    let _ = core.send(
                        c,
                        id,
                        wp_fractional_scale_v1::EVT_PREFERRED_SCALE,
                        vec![Value::Uint((self.scale * 120.0).round() as u32)],
                    );
                }
            }
            "wp_cursor_shape_manager_v1" => match op {
                wp_cursor_shape_manager_v1::REQ_GET_POINTER
                | wp_cursor_shape_manager_v1::REQ_GET_TABLET_TOOL_V2 => {
                    self.objs.insert((c, a[0].as_uint()), Obj::CursorDevice);
                }
                _ => {}
            },
            "wp_cursor_shape_device_v1" => {
                if op == wp_cursor_shape_device_v1::REQ_SET_SHAPE {
                    let shape = a[1].as_uint();
                    if !(1..=34).contains(&shape) {
                        return Err(Fatal::new(
                            o.id,
                            wp_cursor_shape_device_v1::ERROR_INVALID_SHAPE,
                            "unknown cursor shape",
                        ));
                    }
                    // Only the client that has the pointer may set it.
                    if self.input.pointer_focus.is_some_and(|k| k.0 == c) {
                        self.events
                            .push(UiEvent::SetCursorShape { client: c, shape });
                    }
                }
            }
            "zxdg_decoration_manager_v1" => {
                if op == zxdg_decoration_manager_v1::REQ_GET_TOPLEVEL_DECORATION {
                    let id = a[0].as_uint();
                    let toplevel_id = a[1].as_uint();
                    let xdg = match self.objs.get(&(c, toplevel_id)) {
                        Some(Obj::Toplevel { xdg }) => *xdg,
                        _ => 0,
                    };
                    self.objs.insert((c, id), Obj::Decoration { xdg });
                    // The WM frames its windows: always server side.
                    let _ = core.send(
                        c,
                        id,
                        zxdg_toplevel_decoration_v1::EVT_CONFIGURE,
                        vec![Value::Uint(zxdg_toplevel_decoration_v1::MODE_SERVER_SIDE)],
                    );
                }
            }
            "zxdg_toplevel_decoration_v1" => {
                if matches!(
                    op,
                    zxdg_toplevel_decoration_v1::REQ_SET_MODE
                        | zxdg_toplevel_decoration_v1::REQ_UNSET_MODE
                ) {
                    let xdg = match self.objs.get(&(c, o.id)) {
                        Some(Obj::Decoration { xdg }) => *xdg,
                        _ => 0,
                    };
                    let _ = core.send(
                        c,
                        o.id,
                        zxdg_toplevel_decoration_v1::EVT_CONFIGURE,
                        vec![Value::Uint(zxdg_toplevel_decoration_v1::MODE_SERVER_SIDE)],
                    );
                    if xdg != 0 {
                        self.send_xdg_configure(core, c, xdg);
                    }
                }
            }
            "wp_single_pixel_buffer_manager_v1" => {
                if op == wp_single_pixel_buffer_manager_v1::REQ_CREATE_U32_RGBA_BUFFER {
                    let id = a[0].as_uint();
                    let r = (a[1].as_uint() >> 24) as u8;
                    let g = (a[2].as_uint() >> 24) as u8;
                    let b = (a[3].as_uint() >> 24) as u8;
                    let alpha = (a[4].as_uint() >> 24) as u8;
                    // `WL_SHM_FORMAT_ARGB8888` in little-endian memory order: `[B, G, R, A]`.
                    self.objs.insert(
                        (c, id),
                        Obj::SinglePixel {
                            rgba: [b, g, r, alpha],
                        },
                    );
                }
            }
            "wp_presentation" => {
                if op == wp_presentation::REQ_FEEDBACK {
                    let surf = a[0].as_uint();
                    let cb = a[1].as_uint();
                    self.objs.insert((c, cb), Obj::PresentationFeedback);
                    if let Some(s) = self.surface((c, surf)) {
                        s.queue_presentation_feedback(cb);
                    } else {
                        let _ = core.send(c, cb, wp_presentation_feedback::EVT_DISCARDED, vec![]);
                        core.destroy_object(self, c, cb);
                    }
                }
            }
            "zwp_relative_pointer_manager_v1" => {
                if op == zwp_relative_pointer_manager_v1::REQ_GET_RELATIVE_POINTER {
                    let id = a[0].as_uint();
                    self.objs.insert((c, id), Obj::RelativePointer);
                    self.input.rel_pointer_add(c, id);
                }
            }
            "zwp_pointer_constraints_v1" => {
                let locked = match op {
                    zwp_pointer_constraints_v1::REQ_LOCK_POINTER => Some(true),
                    zwp_pointer_constraints_v1::REQ_CONFINE_POINTER => Some(false),
                    _ => None,
                };
                if let Some(locked) = locked {
                    let id = a[0].as_uint();
                    let surf = a[1].as_uint();
                    let lifetime = a[4].as_uint();
                    let k = (c, surf);
                    if self.input.has_constraint(k) {
                        return Err(Fatal::new(
                            o.id,
                            zwp_pointer_constraints_v1::ERROR_ALREADY_CONSTRAINED,
                            "surface already has a pointer constraint",
                        ));
                    }
                    let obj = if locked {
                        Obj::LockedPointer
                    } else {
                        Obj::ConfinedPointer
                    };
                    self.objs.insert((c, id), obj);
                    self.input.constraints.push(input::PointerConstraint {
                        client: c,
                        obj_id: id,
                        surface: surf,
                        locked,
                        lifetime,
                        active: false,
                        spent: false,
                    });
                    if self.input.pointer_focus == Some(k) {
                        self.activate_pointer_constraint(core, k);
                    }
                }
            }
            "zwp_relative_pointer_v1" | "zwp_locked_pointer_v1" | "zwp_confined_pointer_v1" => {}
            _ => {}
        }
        Ok(())
    }

    pub(crate) fn ext_gone(&mut self, c: ClientId, o: ObjRef) {
        let k = (c, o.id);
        match self.objs.remove(&k) {
            Some(Obj::Viewport { surface }) => {
                if let Some(s) = self.surface((c, surface)) {
                    s.viewport_obj = None;
                    *s.pending_viewport() = Default::default();
                }
            }
            Some(Obj::FractionalScale) => self.fractional.retain(|&f| f != k),
            Some(Obj::RelativePointer) => self.input.rel_pointer_gone(c, o.id),
            Some(Obj::LockedPointer | Obj::ConfinedPointer) => {
                if let Some(surface) = self.input.constraint_gone(c, o.id) {
                    self.events.push(UiEvent::PointerConstraint {
                        surface,
                        locked: false,
                    });
                }
            }
            _ => {}
        }
    }

    /// Keep the advertised mode in sync with the host's logical display size.
    pub fn set_output_size(&mut self, core: &mut Core, width: i32, height: i32) {
        if width <= 0 || height <= 0 || (self.output.width, self.output.height) == (width, height) {
            return;
        }
        self.output.width = width;
        self.output.height = height;
        for (c, id) in self.outputs.clone() {
            if let Some(o) = core.obj(c, id) {
                self.send_output(core, c, id, o.version);
            }
        }
    }

    /// Update the advertised output refresh rate in millihertz (`wl_output.mode` and
    /// `wp_presentation_feedback.presented`). Non-positive values are ignored.
    pub fn set_output_refresh(&mut self, core: &mut Core, refresh_mhz: i32) {
        if refresh_mhz <= 0 || self.output.refresh_mhz == refresh_mhz {
            return;
        }
        self.output.refresh_mhz = refresh_mhz;
        for (c, id) in self.outputs.clone() {
            if let Some(o) = core.obj(c, id) {
                self.send_output(core, c, id, o.version);
            }
        }
    }

    /// The output's scale changed: tell fractional-scale objects (`preferred_scale` in 120ths)
    /// and, when the integer scale (the fractional one rounded up) changed, every surface
    /// (`preferred_buffer_scale`) and wl_output (`scale` + `done`). A non-finite or non-positive
    /// scale is ignored.
    pub fn set_scale(&mut self, core: &mut Core, scale: f64) {
        if !scale.is_finite() || scale <= 0.0 || (self.scale - scale).abs() < 1e-9 {
            return;
        }
        self.scale = scale;
        let integer = scale.ceil().clamp(1.0, 64.0) as i32;
        let integer_changed = integer != self.output.scale;
        self.output.scale = integer;
        let frac120 = (scale.clamp(1.0 / 120.0, 64.0) * 120.0)
            .round()
            .clamp(1.0, 64.0 * 120.0) as u32;
        for (c, id) in self.fractional.clone() {
            let _ = core.send(
                c,
                id,
                wp_fractional_scale_v1::EVT_PREFERRED_SCALE,
                vec![Value::Uint(frac120)],
            );
        }
        if !integer_changed {
            return;
        }
        let surfaces: Vec<SurfKey> = self
            .objs
            .iter()
            .filter(|(_, o)| matches!(o, Obj::Surface(_)))
            .map(|(k, _)| *k)
            .collect();
        for k in surfaces {
            let _ = core.send(
                k.0,
                k.1,
                wl_surface::EVT_PREFERRED_BUFFER_SCALE,
                vec![Value::Int(self.output.scale)],
            );
        }
        for (c, id) in self.outputs.clone() {
            if let Some(o) = core.obj(c, id) {
                self.send_output(core, c, id, o.version);
            }
        }
    }
}
