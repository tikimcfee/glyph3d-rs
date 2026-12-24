//! Zero-allocation color science: HDR/SDR transfer curves, wide-gamut primary matrices with
//! Bradford chromatic adaptation, Planckian white balance, and Ottosson OKLab / OKLCH perceptual
//! color spaces.
//!
//! Numerical formulations, continuous transfer knees, precomputed 5x5 primary matrices, and
//! bit-threshold sRGB byte tables are adapted from `anomalyco/blood` (`pkg/color`, MIT License — see `NOTICE`).
//! Curves evaluate in `f64` and round only at the `f32` channel boundary; negative and HDR
//! excursions survive via odd reflection through the origin, and non-finite inputs sanitize to
//! `0.0`.

/// Straight linear-light RGB (`f32` channels, unbounded for wide-gamut/HDR excursions).
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct LinearRgb {
    pub r: f32,
    pub g: f32,
    pub b: f32,
}

impl LinearRgb {
    #[inline]
    #[must_use]
    pub const fn new(r: f32, g: f32, b: f32) -> Self {
        Self { r, g, b }
    }

    /// Replace any non-finite (`NaN`, `±inf`) channel with `0.0`.
    #[inline]
    #[must_use]
    pub fn clean(self) -> Self {
        Self::new(finite_f32(self.r), finite_f32(self.g), finite_f32(self.b))
    }

    /// Decode three gamma-encoded sRGB `0..=255` bytes to linear sRGB via exact 256-entry LUT.
    #[inline]
    #[must_use]
    pub const fn from_srgb_u8(r: u8, g: u8, b: u8) -> Self {
        Self::new(from_srgb_u8(r), from_srgb_u8(g), from_srgb_u8(b))
    }

    /// Encode linear sRGB into three sRGB `0..=255` bytes (clamped to `[0, 1]`, non-finite -> `0`).
    #[inline]
    #[must_use]
    pub fn to_srgb_u8(self) -> [u8; 3] {
        [to_srgb_u8(self.r), to_srgb_u8(self.g), to_srgb_u8(self.b)]
    }

    /// CIE relative luminance `Y` for linear sRGB / Rec.709 light.
    #[inline]
    #[must_use]
    pub fn relative_luminance_srgb(self) -> f32 {
        let c = self.clean();
        (0.212_639_005_871_510_22 * f64::from(c.r)
            + 0.715_168_678_767_756_4 * f64::from(c.g)
            + 0.072_192_315_360_733_73 * f64::from(c.b)) as f32
    }
}

/// Electro-optical / opto-electronic transfer function, independent of primaries.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Transfer {
    Linear,
    Srgb,
    Rec709,
    Gamma22,
    Gamma24,
    /// SMPTE ST 2084 PQ (`1.0` linear = 10,000 cd/m², `0.01` = 100 cd/m²).
    Pq,
    /// ITU-R BT.2100 HLG scene OETF (`1/12` linear encodes to `0.5`).
    Hlg,
}

// Upper intersection of the two sRGB branches (continuous join with zero double-inverse overlap).
const SRGB_KNEE: f64 = 0.003_130_668_442_500_63;
// Unrounded BT.709 coefficients so 10-bit values have exact continuous preimages.
const REC_ALPHA: f64 = 1.099_296_826_809_442;
const REC_BETA: f64 = 0.018_053_968_510_807;
const HLG_A: f64 = 0.178_832_77;
const HLG_B: f64 = 0.284_668_92;
const HLG_C: f64 = 0.559_910_729_529_562;
const PQ_M1: f64 = 0.159_301_757_812_5;
const PQ_M2: f64 = 78.843_75;
const PQ_C1: f64 = 0.835_937_5;
const PQ_C2: f64 = 18.851_562_5;
const PQ_C3: f64 = 18.687_5;
const CHANNEL_MAX: f64 = f32::MAX as f64;
const CHANNEL_MAX_F32: f32 = f32::MAX;

#[inline]
fn finite_f32(x: f32) -> f32 {
    if x.is_finite() {
        x
    } else {
        0.0
    }
}

#[inline]
fn channel(x: f64) -> f32 {
    if (-CHANNEL_MAX..=CHANNEL_MAX).contains(&x) {
        x as f32
    } else if x < -CHANNEL_MAX {
        -CHANNEL_MAX_F32
    } else if x > CHANNEL_MAX {
        CHANNEL_MAX_F32
    } else {
        0.0
    }
}

impl Transfer {
    /// Encode linear light to signal (odd-reflected for negative/wide-gamut values).
    #[inline]
    #[must_use]
    pub fn encode(self, linear: f64) -> f64 {
        if !linear.is_finite() {
            return 0.0;
        }
        let x = linear.abs().min(CHANNEL_MAX);
        let y = match self {
            Self::Linear => x,
            Self::Srgb => {
                if x <= SRGB_KNEE {
                    12.92 * x
                } else {
                    1.055 * x.powf(1.0 / 2.4) - 0.055
                }
            }
            Self::Rec709 => {
                if x < REC_BETA {
                    4.5 * x
                } else {
                    REC_ALPHA * x.powf(0.45) - (REC_ALPHA - 1.0)
                }
            }
            Self::Gamma22 => x.powf(1.0 / 2.2),
            Self::Gamma24 => x.powf(1.0 / 2.4),
            Self::Pq => {
                let p = x.powf(PQ_M1);
                ((PQ_C1 + PQ_C2 * p) / (1.0 + PQ_C3 * p)).powf(PQ_M2)
            }
            Self::Hlg => {
                if x <= 1.0 / 12.0 {
                    (3.0 * x).sqrt()
                } else {
                    HLG_A * (12.0 * x - HLG_B).ln() + HLG_C
                }
            }
        };
        y.copysign(linear)
    }

    /// Decode signal to linear light (saturating only at finite `f32` storage bounds).
    #[inline]
    #[must_use]
    pub fn decode(self, signal: f64) -> f64 {
        if !signal.is_finite() {
            return 0.0;
        }
        let x = signal.abs();
        let y = match self {
            Self::Linear => x,
            Self::Srgb => {
                if x <= 12.92 * SRGB_KNEE {
                    x / 12.92
                } else {
                    ((x + 0.055) / 1.055).powf(2.4)
                }
            }
            Self::Rec709 => {
                if x < 4.5 * REC_BETA {
                    x / 4.5
                } else {
                    ((x + (REC_ALPHA - 1.0)) / REC_ALPHA).powf(1.0 / 0.45)
                }
            }
            Self::Gamma22 => x.powf(2.2),
            Self::Gamma24 => x.powf(2.4),
            Self::Pq => {
                let p = x.powf(1.0 / PQ_M2);
                let d = PQ_C2 - PQ_C3 * p;
                if d <= 0.0 {
                    CHANNEL_MAX
                } else if p <= PQ_C1 {
                    0.0
                } else {
                    ((p - PQ_C1) / d).powf(1.0 / PQ_M1)
                }
            }
            Self::Hlg => {
                if x <= 0.5 {
                    x * x / 3.0
                } else {
                    (((x - HLG_C) / HLG_A).exp() + HLG_B) / 12.0
                }
            }
        };
        y.min(CHANNEL_MAX).copysign(signal)
    }

    /// Encode all three channels of `rgb` from linear light to signal.
    #[inline]
    #[must_use]
    pub fn encode_rgb(self, rgb: LinearRgb) -> LinearRgb {
        LinearRgb::new(
            self.encode(f64::from(rgb.r)) as f32,
            self.encode(f64::from(rgb.g)) as f32,
            self.encode(f64::from(rgb.b)) as f32,
        )
    }

    /// Decode all three channels of `rgb` from signal to linear light.
    #[inline]
    #[must_use]
    pub fn decode_rgb(self, rgb: LinearRgb) -> LinearRgb {
        LinearRgb::new(
            self.decode(f64::from(rgb.r)) as f32,
            self.decode(f64::from(rgb.g)) as f32,
            self.decode(f64::from(rgb.b)) as f32,
        )
    }
}

// Bit-exact `f32` values of `Transfer::Srgb.decode(v as f64 / 255.0)` for `0..=255`.
#[rustfmt::skip]
const SRGB_U8_TO_LINEAR: [f32; 256] = [
    0.0, 0.000303527, 0.000607054, 0.000910581, 0.001214108, 0.001517635, 0.001821162, 0.0021246888,
    0.002428216, 0.0027317428, 0.00303527, 0.0033465358, 0.0036765074, 0.004024717, 0.004391442, 0.0047769533,
    0.0051815165, 0.0056053917, 0.006048833, 0.0065120906, 0.00699541, 0.007499032, 0.008023193, 0.008568126,
    0.009134059, 0.009721218, 0.010329823, 0.010960094, 0.011612245, 0.012286488, 0.0129830325, 0.013702083,
    0.014443844, 0.015208514, 0.015996294, 0.016807375, 0.017641954, 0.01850022, 0.019382361, 0.020288562,
    0.02121901, 0.022173885, 0.023153367, 0.024157632, 0.02518686, 0.026241222, 0.027320892, 0.02842604,
    0.029556835, 0.030713445, 0.031896032, 0.033104766, 0.034339808, 0.035601314, 0.03688945, 0.038204372,
    0.039546236, 0.0409152, 0.04231141, 0.04373503, 0.045186203, 0.046665087, 0.048171826, 0.049706567,
    0.051269457, 0.052860647, 0.054480277, 0.05612849, 0.05780543, 0.059511237, 0.061246052, 0.063010015,
    0.064803265, 0.06662594, 0.06847817, 0.070360094, 0.07227185, 0.07421357, 0.07618538, 0.07818742,
    0.08021982, 0.08228271, 0.08437621, 0.08650046, 0.08865558, 0.09084171, 0.093058966, 0.09530747,
    0.09758735, 0.099898726, 0.10224173, 0.104616486, 0.107023105, 0.10946171, 0.11193243, 0.114435375,
    0.116970666, 0.11953843, 0.122138776, 0.12477182, 0.12743768, 0.13013647, 0.13286832, 0.13563333,
    0.13843161, 0.14126329, 0.14412847, 0.14702727, 0.14995979, 0.15292615, 0.15592647, 0.15896083,
    0.16202937, 0.1651322, 0.1682694, 0.17144111, 0.1746474, 0.17788842, 0.18116425, 0.18447499,
    0.18782078, 0.19120169, 0.19461784, 0.19806932, 0.20155625, 0.20507874, 0.20863687, 0.21223076,
    0.2158605, 0.2195262, 0.22322796, 0.22696587, 0.23074006, 0.23455058, 0.23839757, 0.24228112,
    0.24620132, 0.25015828, 0.2541521, 0.25818285, 0.26225066, 0.2663556, 0.2704978, 0.2746773,
    0.27889428, 0.28314874, 0.28744084, 0.29177064, 0.29613826, 0.30054379, 0.3049873, 0.30946892,
    0.31398872, 0.31854677, 0.3231432, 0.3277781, 0.33245152, 0.33716363, 0.34191442, 0.34670407,
    0.3515326, 0.35640013, 0.3613068, 0.3662526, 0.3712377, 0.37626213, 0.38132602, 0.38642943,
    0.39157248, 0.39675522, 0.40197778, 0.4072402, 0.4125426, 0.41788507, 0.42326766, 0.4286905,
    0.43415365, 0.43965718, 0.4452012, 0.4507858, 0.45641103, 0.462077, 0.4677838, 0.47353148,
    0.47932017, 0.48514995, 0.49102086, 0.49693298, 0.5028865, 0.50888133, 0.5149177, 0.52099556,
    0.5271151, 0.5332764, 0.5394795, 0.54572445, 0.55201143, 0.5583404, 0.5647115, 0.57112485,
    0.57758045, 0.58407843, 0.59061885, 0.59720176, 0.60382736, 0.61049557, 0.6172066, 0.6239604,
    0.63075715, 0.63759685, 0.6444797, 0.65140563, 0.65837485, 0.6653873, 0.67244315, 0.6795425,
    0.6866853, 0.69387174, 0.7011019, 0.70837575, 0.7156935, 0.7230551, 0.73046076, 0.7379104,
    0.7454042, 0.7529422, 0.7605245, 0.76815116, 0.7758222, 0.7835378, 0.7912979, 0.7991027,
    0.80695224, 0.8148466, 0.82278574, 0.8307699, 0.838799, 0.8468732, 0.8549926, 0.8631572,
    0.8713671, 0.8796224, 0.8879231, 0.8962694, 0.9046612, 0.91309863, 0.92158186, 0.9301109,
    0.9386857, 0.9473065, 0.9559733, 0.9646863, 0.9734453, 0.9822506, 0.9911021, 1.0,
];

/// Decode one gamma-encoded sRGB byte `0..=255` to linear `f32` in `[0.0, 1.0]`.
#[inline]
#[must_use]
pub const fn from_srgb_u8(v: u8) -> f32 {
    SRGB_U8_TO_LINEAR[v as usize]
}

// Exact ascending f32 bit thresholds where rounded `Transfer::Srgb.encode(x) * 255` steps k -> k+1.
#[rustfmt::skip]
const SRGB_THRESH: [u32; 256] = [
    0x391f22b4, 0x39eeb40e, 0x3a46eb61, 0x3a8b3e5e, 0x3ab3070b, 0x3adacfb8, 0x3b014c33, 0x3b153089,
    0x3b2914df, 0x3b3cf936, 0x3b50f2d1, 0x3b65fb9b, 0x3b7c3403, 0x3b89d060, 0x3b962333, 0x3ba314bd,
    0x3bb0a731, 0x3bbedcb7, 0x3bcdb76d, 0x3bdd3967, 0x3bed64af, 0x3bfe3b46, 0x3c07df91, 0x3c10f91b,
    0x3c1a6b32, 0x3c2436c8, 0x3c2e5cc7, 0x3c38de1a, 0x3c43bba4, 0x3c4ef648, 0x3c5a8ee4, 0x3c668654,
    0x3c72dd71, 0x3c7f950f, 0x3c865702, 0x3c8d148f, 0x3c940396, 0x3c9b247c, 0x3ca277a6, 0x3ca9fd78,
    0x3cb1b653, 0x3cb9a298, 0x3cc1c2a9, 0x3cca16e3, 0x3cd29fa4, 0x3cdb5d4b, 0x3ce45032, 0x3ced78b5,
    0x3cf6d72e, 0x3d0035fc, 0x3d051bb4, 0x3d0a1cec, 0x3d0f39d0, 0x3d14728a, 0x3d19c745, 0x3d1f382c,
    0x3d24c567, 0x3d2a6f22, 0x3d303584, 0x3d3618b7, 0x3d3c18e4, 0x3d423632, 0x3d4870ca, 0x3d4ec8d2,
    0x3d553e73, 0x3d5bd1d3, 0x3d628318, 0x3d69526a, 0x3d703fee, 0x3d774bca, 0x3d7e7624, 0x3d82df90,
    0x3d869372, 0x3d8a56cb, 0x3d8e29ab, 0x3d920c27, 0x3d95fe4f, 0x3d9a0035, 0x3d9e11ec, 0x3da23384,
    0x3da66510, 0x3daaa6a0, 0x3daef847, 0x3db35a15, 0x3db7cc1b, 0x3dbc4e6b, 0x3dc0e114, 0x3dc58429,
    0x3dca37b9, 0x3dcefbd6, 0x3dd3d08f, 0x3dd8b5f5, 0x3dddac19, 0x3de2b30a, 0x3de7cad9, 0x3decf395,
    0x3df22d50, 0x3df77817, 0x3dfcd3fc, 0x3e012087, 0x3e03dfae, 0x3e06a77b, 0x3e0977f6, 0x3e0c5126,
    0x3e0f3314, 0x3e121dc5, 0x3e151143, 0x3e180d95, 0x3e1b12c2, 0x3e1e20d1, 0x3e2137cb, 0x3e2457b6,
    0x3e278099, 0x3e2ab27d, 0x3e2ded68, 0x3e313161, 0x3e347e70, 0x3e37d49c, 0x3e3b33ec, 0x3e3e9c67,
    0x3e420e15, 0x3e4588fb, 0x3e490d22, 0x3e4c9a90, 0x3e50314c, 0x3e53d15d, 0x3e577aca, 0x3e5b2d9a,
    0x3e5ee9d4, 0x3e62af7e, 0x3e667e9f, 0x3e6a573e, 0x3e6e3962, 0x3e722511, 0x3e761a52, 0x3e7a192c,
    0x3e7e21a5, 0x3e8119e2, 0x3e8327c7, 0x3e853a86, 0x3e875222, 0x3e896e9d, 0x3e8b8ffc, 0x3e8db641,
    0x3e8fe170, 0x3e92118b, 0x3e944696, 0x3e968095, 0x3e98bf89, 0x3e9b0377, 0x3e9d4c62, 0x3e9f9a4c,
    0x3ea1ed38, 0x3ea4452b, 0x3ea6a226, 0x3ea9042e, 0x3eab6b44, 0x3eadd76d, 0x3eb048aa, 0x3eb2bf00,
    0x3eb53a71, 0x3eb7bb00, 0x3eba40b1, 0x3ebccb85, 0x3ebf5b81, 0x3ec1f0a7, 0x3ec48af9, 0x3ec72a7c,
    0x3ec9cf32, 0x3ecc791e, 0x3ecf2842, 0x3ed1dca2, 0x3ed49641, 0x3ed75521, 0x3eda1946, 0x3edce2b2,
    0x3edfb168, 0x3ee2856a, 0x3ee55ebd, 0x3ee83d63, 0x3eeb215d, 0x3eee0ab1, 0x3ef0f95f, 0x3ef3ed6b,
    0x3ef6e6d8, 0x3ef9e5a8, 0x3efce9de, 0x3efff37e, 0x3f018145, 0x3f030b82, 0x3f049877, 0x3f062827,
    0x3f07ba92, 0x3f094fb9, 0x3f0ae79f, 0x3f0c8244, 0x3f0e1faa, 0x3f0fbfd2, 0x3f1162be, 0x3f13086e,
    0x3f14b0e4, 0x3f165c22, 0x3f180a29, 0x3f19bafa, 0x3f1b6e96, 0x3f1d24ff, 0x3f1ede36, 0x3f209a3c,
    0x3f225913, 0x3f241abc, 0x3f25df38, 0x3f27a689, 0x3f2970af, 0x3f2b3dad, 0x3f2d0d83, 0x3f2ee032,
    0x3f30b5bd, 0x3f328e24, 0x3f346968, 0x3f36478b, 0x3f38288f, 0x3f3a0c73, 0x3f3bf33a, 0x3f3ddce5,
    0x3f3fc975, 0x3f41b8eb, 0x3f43ab48, 0x3f45a08f, 0x3f4798bf, 0x3f4993db, 0x3f4b91e3, 0x3f4d92d8,
    0x3f4f96bd, 0x3f519d92, 0x3f53a758, 0x3f55b411, 0x3f57c3be, 0x3f59d65f, 0x3f5bebf7, 0x3f5e0486,
    0x3f60200e, 0x3f623e90, 0x3f64600c, 0x3f668485, 0x3f68abfb, 0x3f6ad670, 0x3f6d03e5, 0x3f6f345a,
    0x3f7167d2, 0x3f739e4d, 0x3f75d7cc, 0x3f781451, 0x3f7a53dd, 0x3f7c9671, 0x3f7edc0e, 0xffffffff,
];

/// Encode a linear `f32` to a bit-exact rounded sRGB `0..=255` byte (clamped outside `[0, 1]`,
/// non-finite -> `0`).
#[inline]
#[must_use]
pub fn to_srgb_u8(linear: f32) -> u8 {
    let u = linear.to_bits();
    if u.wrapping_sub(0x391f_22b4) >= 0x7f80_0000 - 0x391f_22b4 {
        return 0;
    }
    if u >= 0x3f7e_dc0e {
        return 255;
    }
    let est = if u < 0x3b65_fb9b {
        (linear * 3294.6) as usize
    } else {
        let s = linear.sqrt();
        ((((-61.397_778 * s + 174.308_03) * s - 209.621_26) * s + 360.193_05) * s - 8.816_253)
            as usize
    };
    let step = usize::from(u >= SRGB_THRESH[est & 255]);
    (est + step) as u8
}

/// RGB primary chromaticities paired with their native reference white (D65 or ACES D60).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Primaries {
    Rec709,
    Srgb,
    DisplayP3,
    Rec2020,
    AcesAP0,
    AcesAP1,
}

/// Explicit linear RGB working color space aligned 1:1 with [`Primaries`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ColorSpace {
    LinearRec709,
    LinearSrgb,
    LinearDisplayP3,
    LinearRec2020,
    Aces2065_1,
    AcesCg,
}

impl ColorSpace {
    #[inline]
    #[must_use]
    pub const fn primaries(self) -> Primaries {
        match self {
            Self::LinearRec709 => Primaries::Rec709,
            Self::LinearSrgb => Primaries::Srgb,
            Self::LinearDisplayP3 => Primaries::DisplayP3,
            Self::LinearRec2020 => Primaries::Rec2020,
            Self::Aces2065_1 => Primaries::AcesAP0,
            Self::AcesCg => Primaries::AcesAP1,
        }
    }
}

/// Row-major 3x3 `f64` basis-conversion matrix acting on column vectors.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ColorMatrix {
    pub x: [f64; 3],
    pub y: [f64; 3],
    pub z: [f64; 3],
}

const IDENTITY: ColorMatrix = ColorMatrix {
    x: [1.0, 0.0, 0.0],
    y: [0.0, 1.0, 0.0],
    z: [0.0, 0.0, 1.0],
};

#[inline]
fn dot3(a: [f64; 3], b: [f64; 3]) -> f64 {
    a[0] * b[0] + a[1] * b[1] + a[2] * b[2]
}

impl ColorMatrix {
    #[inline]
    fn mul_vec(self, v: [f64; 3]) -> [f64; 3] {
        [dot3(self.x, v), dot3(self.y, v), dot3(self.z, v)]
    }

    /// Multiply `self` by cleaned `rgb`, saturating only at finite `f32` storage limits.
    #[inline]
    #[must_use]
    pub fn apply(self, rgb: LinearRgb) -> LinearRgb {
        let c = rgb.clean();
        let p = self.mul_vec([f64::from(c.r), f64::from(c.g), f64::from(c.b)]);
        LinearRgb::new(channel(p[0]), channel(p[1]), channel(p[2]))
    }

    #[inline]
    fn times(self, rhs: Self) -> Self {
        let c0 = self.mul_vec([rhs.x[0], rhs.y[0], rhs.z[0]]);
        let c1 = self.mul_vec([rhs.x[1], rhs.y[1], rhs.z[1]]);
        let c2 = self.mul_vec([rhs.x[2], rhs.y[2], rhs.z[2]]);
        Self {
            x: [c0[0], c1[0], c2[0]],
            y: [c0[1], c1[1], c2[1]],
            z: [c0[2], c1[2], c2[2]],
        }
    }

    #[inline]
    fn scale_cols(self, s: [f64; 3]) -> Self {
        Self {
            x: [self.x[0] * s[0], self.x[1] * s[1], self.x[2] * s[2]],
            y: [self.y[0] * s[0], self.y[1] * s[1], self.y[2] * s[2]],
            z: [self.z[0] * s[0], self.z[1] * s[1], self.z[2] * s[2]],
        }
    }
}

impl Primaries {
    #[inline]
    const fn index(self) -> usize {
        match self {
            Self::Rec709 | Self::Srgb => 0,
            Self::DisplayP3 => 1,
            Self::Rec2020 => 2,
            Self::AcesAP0 => 3,
            Self::AcesAP1 => 4,
        }
    }

    /// Native-white RGB-to-CIE-XYZ matrix.
    #[inline]
    #[must_use]
    pub const fn to_xyz(self) -> ColorMatrix {
        PRIM_TO_XYZ[self.index()]
    }

    /// Precomputed linear source-to-destination basis matrix (with Bradford D65 <-> ACES
    /// chromatic adaptation where white points differ).
    #[inline]
    #[must_use]
    pub const fn conversion(self, dst: Self) -> ColorMatrix {
        let si = self.index();
        let di = dst.index();
        if si == di {
            IDENTITY
        } else {
            PRIM_CONV[si * 5 + di]
        }
    }
}

/// Convert linear `rgb` from `from` to `to` without gamut clipping.
#[inline]
#[must_use]
pub fn convert_space(rgb: LinearRgb, from: ColorSpace, to: ColorSpace) -> LinearRgb {
    if from == to {
        return rgb.clean();
    }
    from.primaries().conversion(to.primaries()).apply(rgb)
}

#[rustfmt::skip]
const PRIM_TO_XYZ: [ColorMatrix; 5] = [
    ColorMatrix { x: [0.41239079926595923, 0.3575843393838782, 0.18048078840183432], y: [0.21263900587151022, 0.7151686787677564, 0.07219231536073373], z: [0.019330818715591818, 0.11919477979462605, 0.9505321522496608] },
    ColorMatrix { x: [0.486570948648216, 0.265667693169093, 0.1982172852343625], y: [0.2289745640697487, 0.6917385218365062, 0.079286914093745], z: [-3.9720755169334855e-17, 0.04511338185890262, 1.0439443689009757] },
    ColorMatrix { x: [0.636958048301291, 0.1446169035862084, 0.16888097516417205], y: [0.2627002120112669, 0.6779980715188711, 0.05930171646986194], z: [4.9941065744660724e-17, 0.028072693049087445, 1.0609850577107907] },
    ColorMatrix { x: [0.9525523959381859, 0.0, 9.367863166046855e-05], y: [0.3439664497650751, 0.7281660966134857, -0.07213254637856079], z: [0.0, 0.0, 1.0088251843515859] },
    ColorMatrix { x: [0.6624541811085054, 0.1340042064564331, 0.1561876870049078], y: [0.27222871678091454, 0.6740817658111483, 0.05368951740793705], z: [-0.005574649490394108, 0.004060733528982825, 1.0103391003129971] },
];

#[rustfmt::skip]
const PRIM_CONV: [ColorMatrix; 25] = [
    IDENTITY,
    ColorMatrix { x: [0.8224619687143623, 0.177538031285638, 0.0], y: [0.03319419885096158, 0.9668058011490387, -2.0816681711721685e-17], z: [0.017082630721120033, 0.07239744066396347, 0.9105199286149167] },
    ColorMatrix { x: [0.627403895934699, 0.3292830383778841, 0.04331306568741719], y: [0.06909728935823194, 0.9195403950754591, 0.011362315566309162], z: [0.016391438875150238, 0.08801330787722589, 0.8955952532476248] },
    ColorMatrix { x: [0.4396329819194912, 0.3829886981515543, 0.1773783199289548], y: [0.08977644295884234, 0.8134394287489809, 0.09678412829217709], z: [0.017541170383172707, 0.11154655330238708, 0.8709122763144408] },
    ColorMatrix { x: [0.6130974024011873, 0.33952314618410606, 0.047379451414706564], y: [0.07019372246958168, 0.9163538790573443, 0.01345239847307408], z: [0.02061559288222692, 0.10956977293813555, 0.8698146341796381] },
    ColorMatrix { x: [1.22494017628056, -0.22494017628056007, 0.0], y: [-0.042056954709688066, 1.0420569547096876, -6.938893903907228e-18], z: [-0.01963755459033443, -0.07863604555063183, 1.098273600140966] },
    IDENTITY,
    ColorMatrix { x: [0.7538330343617219, 0.19859736905261643, 0.0475695965856619], y: [0.04574384896535816, 0.9417772198116935, 0.012478931222948117], z: [-0.0012103403545183939, 0.017601717301089996, 0.983608623053429] },
    ColorMatrix { x: [0.5189334875979807, 0.28625658638668994, 0.1948099260153293], y: [0.07385938304705994, 0.8198451639369855, 0.10629545301595444], z: [-0.000307011368446643, 0.04380705025362232, 0.9564999611148245] },
    ColorMatrix { x: [0.7357979140288917, 0.21216648529317428, 0.05203560067793378], y: [0.047179884976730424, 0.9380457009217152, 0.01477441410155389], z: [0.003563664639098905, 0.041141885625132914, 0.9552944497357684] },
    ColorMatrix { x: [1.6604910021084347, -0.58764113878855, -0.07284986331988474], y: [-0.12455047452159063, 1.13289989712596, -0.00834942260436948], z: [-0.0181507633549052, -0.10057889800800746, 1.1187296613629123] },
    ColorMatrix { x: [1.3435782525843323, -0.2821796705261359, -0.061398582058196205], y: [-0.06529745278911947, 1.0757879158485744, -0.010490463059454988], z: [0.0028217872617010515, -0.019598494524494175, 1.016776707262793] },
    IDENTITY,
    ColorMatrix { x: [0.6790856347069117, 0.15770091464315922, 0.16321345064992898], y: [0.04600200308005959, 0.8590546730029077, 0.09494332391703267], z: [-0.0005739431876161907, 0.02846776840802639, 0.9721061747795898] },
    ColorMatrix { x: [0.9748949779244185, 0.019599108637005185, 0.005505913438576149], y: [0.0021795627977039276, 0.9955354688932208, 0.002284968309075118], z: [0.004797239683772719, 0.02453201663458946, 0.9706707436816379] },
    ColorMatrix { x: [2.5216861867438842, -1.1341309882397204, -0.38755519850416387], y: [-0.2764799142299218, 1.3727190876682553, -0.09623917343833402], z: [-0.015378064966034166, -0.15297533586739867, 1.1683534008334338] },
    ColorMatrix { x: [2.0249052859667858, -0.6890697610347662, -0.335835524932019], y: [-0.18359703225617752, 1.2895062077590183, -0.1059091755028409], z: [0.009058561122347653, -0.05927968405755222, 1.0502211229352052] },
    ColorMatrix { x: [1.4904095205417238, -0.26617091926613, -0.22423860127559314], y: [-0.08016749987225591, 1.1821671210975664, -0.10199962122531056], z: [0.003227631191622147, -0.03477647574505767, 1.031548844553437] },
    IDENTITY,
    ColorMatrix { x: [1.4514393161456656, -0.2365107468937402, -0.2149285692519254], y: [-0.07655377339602054, 1.176229699833573, -0.0996759264375522], z: [0.008316148425697723, -0.006032449791021028, 0.9977163013653234] },
    ColorMatrix { x: [1.7050509926579842, -0.6217921206570054, -0.08325887200097881], y: [-0.13025641750704356, 1.140804736575401, -0.010548319068358077], z: [-0.024003356804618025, -0.1289689760649706, 1.1529723328695893] },
    ColorMatrix { x: [1.379214128253343, -0.30886414467371126, -0.07034998357963118], y: [-0.06933485838138231, 1.0822967460023487, -0.012961887620966863], z: [-0.0021590095135703173, -0.04545932483731561, 1.0476183343508865] },
    ColorMatrix { x: [1.0258247476660112, -0.020053190838214913, -0.005771556827795676], y: [-0.0022343695199762282, 1.0045865018884794, -0.0023521323685037013], z: [-0.005013351468089288, -0.025290071810785204, 1.030303423278876] },
    ColorMatrix { x: [0.6954522413574519, 0.14067869647029416, 0.1638690621722541], y: [0.044794563372037716, 0.8596711184564216, 0.0955343181715404], z: [-0.005525882558113543, 0.00402521030597866, 1.001500672252135] },
    IDENTITY,
];

const CONES: ColorMatrix = ColorMatrix {
    x: [0.8951, 0.2664, -0.1614],
    y: [-0.7502, 1.7135, 0.0367],
    z: [0.0389, -0.0685, 1.0296],
};
const CONES_INV: ColorMatrix = ColorMatrix {
    x: [
        0.986_992_905_466_712_3,
        -0.147_054_256_420_990_13,
        0.159_962_651_663_731_25,
    ],
    y: [
        0.432_305_269_723_394_56,
        0.518_360_271_536_777_6,
        0.049_291_228_212_855_6,
    ],
    z: [
        -0.008_528_664_575_177_328,
        0.040_042_821_654_084_87,
        0.968_486_695_787_550_2,
    ],
};
const REC709_FROM_XYZ: ColorMatrix = ColorMatrix {
    x: [
        3.240_969_941_904_523_5,
        -1.537_383_177_570_094_6,
        -0.498_610_760_293_003_55,
    ],
    y: [
        -0.969_243_636_280_879_3,
        1.875_967_501_507_719_7,
        0.041_555_057_407_175_584,
    ],
    z: [
        0.055_630_079_696_993_656,
        -0.203_976_958_888_976_52,
        1.056_971_514_242_878_4,
    ],
};
const D65_X: f64 = 0.950_455_927_051_671_6;
const D65_Z: f64 = 1.089_057_750_759_878_4;
const CONES_D65: [f64; 3] = [
    0.941_379_179_331_306_9,
    1.040_436_382_978_723_5,
    1.089_766_595_744_681,
];
const REF_X: f64 = 0.313_494_107_510_241_2;
const REF_Y: f64 = 0.323_662_539_119_892_07;

fn planckian(k: f64) -> (f64, f64) {
    let u = 1000.0 / k;
    let x = if k <= 4000.0 {
        ((-0.266_123_9 * u - 0.234_358_9) * u + 0.877_695_6) * u + 0.179_910
    } else {
        ((-3.025_846_9 * u + 2.107_037_9) * u + 0.222_634_7) * u + 0.240_390
    };
    let y = if k <= 2222.0 {
        ((-1.106_381_4 * x - 1.348_110_20) * x + 2.185_558_32) * x - 0.202_196_83
    } else if k <= 4000.0 {
        ((-0.954_947_6 * x - 1.374_185_93) * x + 2.091_370_15) * x - 0.167_488_67
    } else {
        ((3.081_758_0 * x - 5.873_386_70) * x + 3.751_129_97) * x - 0.370_014_83
    };
    (x, y)
}

/// Linear Rec.709 / sRGB camera white-balance matrix anchored at D65 (`6500 K`, `tint = 0`).
/// Higher `kelvin` warms; `tint` in `-1..=1` shifts green to magenta (`±0.03` illuminant `y`).
#[must_use]
pub fn white_balance(kelvin: f32, tint: f32) -> ColorMatrix {
    let k = if kelvin.is_finite() {
        kelvin.clamp(1667.0, 25000.0)
    } else {
        6500.0
    };
    let t = if tint.is_finite() {
        tint.clamp(-1.0, 1.0)
    } else {
        0.0
    };
    if k == 6500.0 && t == 0.0 {
        return IDENTITY;
    }
    let (px, py) = planckian(f64::from(k));
    let x = 0.3127 + (px - REF_X);
    let y = 0.3290 + (py - REF_Y);
    let tinted = y + 0.03 * f64::from(t);
    let wx = x * (1.0 - tinted) / (1.0 - y);
    let w = [wx / tinted, 1.0, (1.0 - wx - tinted) / tinted];
    let adapt = if w[0] == D65_X && w[2] == D65_Z {
        IDENTITY
    } else {
        let s = CONES.mul_vec(w);
        CONES_INV
            .scale_cols([
                CONES_D65[0] / s[0],
                CONES_D65[1] / s[1],
                CONES_D65[2] / s[2],
            ])
            .times(CONES)
    };
    REC709_FROM_XYZ.times(adapt).times(PRIM_TO_XYZ[0])
}

/// Björn Ottosson's 2021 perceptually uniform OKLab color coordinates.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Oklab {
    pub l: f32,
    pub a: f32,
    pub b: f32,
}

/// Polar form of [`Oklab`]: lightness `l`, chroma `c`, and hue angle `h_deg` in `0..360`.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Oklch {
    pub l: f32,
    pub c: f32,
    pub h_deg: f32,
}

#[inline]
fn cubed(x: f64) -> f64 {
    x * x * x
}

impl Oklab {
    #[inline]
    #[must_use]
    pub const fn new(l: f32, a: f32, b: f32) -> Self {
        Self { l, a, b }
    }

    /// Convert straight linear sRGB / Rec.709 to OKLab (signed `cbrt` preserves negative gamut).
    #[inline]
    #[must_use]
    pub fn from_linear_srgb(rgb: LinearRgb) -> Self {
        let c = rgb.clean();
        let r = f64::from(c.r);
        let g = f64::from(c.g);
        let b = f64::from(c.b);
        let l = (0.412_221_470_8 * r + 0.536_332_536_3 * g + 0.051_445_992_9 * b).cbrt();
        let m = (0.211_903_498_2 * r + 0.680_699_545_1 * g + 0.107_396_956_6 * b).cbrt();
        let s = (0.088_302_461_9 * r + 0.281_718_837_6 * g + 0.629_978_700_5 * b).cbrt();
        Self {
            l: (0.210_454_255_3 * l + 0.793_617_785_0 * m - 0.004_072_046_8 * s) as f32,
            a: (1.977_998_495_1 * l - 2.428_592_205_0 * m + 0.450_593_709_9 * s) as f32,
            b: (0.025_904_037_1 * l + 0.782_771_766_2 * m - 0.808_675_766_0 * s) as f32,
        }
    }

    /// Convert OKLab back to straight linear sRGB / Rec.709 (without gamut clipping).
    #[inline]
    #[must_use]
    pub fn to_linear_srgb(self) -> LinearRgb {
        let l = f64::from(finite_f32(self.l));
        let a = f64::from(finite_f32(self.a));
        let b = f64::from(finite_f32(self.b));
        let x = cubed(l + 0.396_337_777_4 * a + 0.215_803_757_3 * b);
        let y = cubed(l - 0.105_561_345_8 * a - 0.063_854_172_8 * b);
        let z = cubed(l - 0.089_484_177_5 * a - 1.291_485_548_0 * b);
        LinearRgb::new(
            channel(4.076_741_662_1 * x - 3.307_711_591_3 * y + 0.230_969_929_2 * z),
            channel(-1.268_438_004_6 * x + 2.609_757_401_1 * y - 0.341_319_396_5 * z),
            channel(-0.004_196_086_3 * x - 0.703_418_614_7 * y + 1.707_614_701_0 * z),
        )
    }

    /// Linearly interpolate between `self` and `other` in perceptual OKLab space (`t` clamped to `0..=1`).
    #[inline]
    #[must_use]
    pub fn lerp(self, other: Self, t: f32) -> Self {
        let t = if t.is_finite() {
            t.clamp(0.0, 1.0)
        } else {
            0.0
        };
        Self {
            l: self.l + (other.l - self.l) * t,
            a: self.a + (other.a - self.a) * t,
            b: self.b + (other.b - self.b) * t,
        }
    }

    /// Convert Cartesian OKLab `(l, a, b)` to polar [`Oklch`].
    #[inline]
    #[must_use]
    pub fn to_oklch(self) -> Oklch {
        let a = f64::from(finite_f32(self.a));
        let b = f64::from(finite_f32(self.b));
        let c = a.hypot(b);
        let h_deg = if c <= 1e-7 {
            0.0
        } else {
            b.atan2(a).to_degrees().rem_euclid(360.0)
        };
        Oklch {
            l: finite_f32(self.l),
            c: c as f32,
            h_deg: h_deg as f32,
        }
    }
}

impl Oklch {
    #[inline]
    #[must_use]
    pub const fn new(l: f32, c: f32, h_deg: f32) -> Self {
        Self { l, c, h_deg }
    }

    /// Convert polar OKLCH back to Cartesian [`Oklab`].
    #[inline]
    #[must_use]
    pub fn to_oklab(self) -> Oklab {
        let l = finite_f32(self.l);
        let c = f64::from(finite_f32(self.c).max(0.0));
        let rad = f64::from(finite_f32(self.h_deg)).to_radians();
        let (sin_h, cos_h) = rad.sin_cos();
        Oklab {
            l,
            a: (c * cos_h) as f32,
            b: (c * sin_h) as f32,
        }
    }
}

/// Combined perceptual adjustment in OKLab: hue rotation (degrees), chroma multiplier (`0..=4`),
/// additive lightness (`-1..=1`), and exposure-independent relative-chroma vibrance (`-1..=1`).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PerceptualAdjust {
    pub hue_deg: f32,
    pub saturation: f32,
    pub lightness: f32,
    pub vibrance: f32,
}

impl Default for PerceptualAdjust {
    fn default() -> Self {
        Self {
            hue_deg: 0.0,
            saturation: 1.0,
            lightness: 0.0,
            vibrance: 0.0,
        }
    }
}

impl PerceptualAdjust {
    /// Apply perceptual grading in a single OKLab round-trip on linear Rec.709 / sRGB light.
    #[must_use]
    pub fn apply(self, rgb: LinearRgb) -> LinearRgb {
        let c = rgb.clean();
        let angle = if self.hue_deg == 0.0 || !self.hue_deg.is_finite() {
            0.0
        } else {
            let turns = f64::from(self.hue_deg) / 360.0;
            (turns - turns.trunc()) * std::f64::consts::TAU
        };
        let sat = f64::from(if self.saturation.is_finite() {
            self.saturation.clamp(0.0, 4.0)
        } else {
            1.0
        });
        let delta = f64::from(if self.lightness.is_finite() {
            self.lightness.clamp(-1.0, 1.0)
        } else {
            0.0
        });
        let v = f64::from(if self.vibrance.is_finite() {
            self.vibrance.clamp(-1.0, 1.0)
        } else {
            0.0
        });
        if angle == 0.0 && sat == 1.0 && delta == 0.0 && v == 0.0 {
            return c;
        }
        if c.r == c.g && c.g == c.b {
            if delta == 0.0 {
                return c;
            }
            let grey = channel(cubed(f64::from(c.r).cbrt() + delta));
            return LinearRgb::new(grey, grey, grey);
        }
        let lab = Oklab::from_linear_srgb(c);
        let l = f64::from(lab.l) + delta;
        let a = f64::from(lab.a);
        let b = f64::from(lab.b);
        let scale = if v == 0.0 {
            sat
        } else {
            let limit = 0.16 * l * l;
            let chroma2 = sat * sat * (a * a + b * b);
            sat * (1.0
                + v * if chroma2 < limit {
                    1.0 - chroma2 / limit
                } else {
                    0.0
                })
        };
        if angle == 0.0 && scale == 1.0 && delta == 0.0 {
            return c;
        }
        let (sa, ca) = if angle == 0.0 {
            (0.0, 1.0)
        } else {
            angle.sin_cos()
        };
        let x = scale * ca;
        let y = scale * sa;
        Oklab::new(l as f32, (x * a - y * b) as f32, (y * a + x * b) as f32).to_linear_srgb()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn srgb_u8_lut_and_threshold_table_round_trip_all_256_bytes_bit_exact() {
        for byte in 0u8..=255 {
            let lin = from_srgb_u8(byte);
            let ref_lin = Transfer::Srgb.decode(f64::from(byte) / 255.0) as f32;
            assert_eq!(lin.to_bits(), ref_lin.to_bits(), "byte {byte} LUT drift");
            assert_eq!(to_srgb_u8(lin), byte, "byte {byte} round-trip mismatch");
        }
        assert_eq!(to_srgb_u8(f32::NAN), 0);
        assert_eq!(to_srgb_u8(-1.0), 0);
        assert_eq!(to_srgb_u8(2.0), 255);
    }

    #[test]
    fn transfer_curves_round_trip_sdr_and_hdr_values() {
        let transfers = [
            Transfer::Linear,
            Transfer::Srgb,
            Transfer::Rec709,
            Transfer::Gamma22,
            Transfer::Gamma24,
            Transfer::Pq,
            Transfer::Hlg,
        ];
        for t in transfers {
            for &x in &[0.0, 0.001, 0.02, 0.18, 0.5, 1.0] {
                let enc = t.encode(x);
                let dec = t.decode(enc);
                assert!(
                    (dec - x).abs() < 1e-6,
                    "{t:?} round-trip failed for {x}: enc={enc}, dec={dec}"
                );
            }
            // Signed reflection preserves negative wide-gamut excursions.
            let neg_enc = t.encode(-0.25);
            assert!(neg_enc < 0.0);
            assert!((t.decode(neg_enc) + 0.25).abs() < 1e-6);
            assert_eq!(t.encode(f64::NAN), 0.0);
            assert_eq!(t.decode(f64::INFINITY), 0.0);
        }
    }

    #[test]
    fn primary_conversions_round_trip_across_all_spaces_including_bradford_aces() {
        let spaces = [
            ColorSpace::LinearSrgb,
            ColorSpace::LinearDisplayP3,
            ColorSpace::LinearRec2020,
            ColorSpace::Aces2065_1,
            ColorSpace::AcesCg,
        ];
        let sample = LinearRgb::new(0.42, 0.27, 0.73);
        for &a in &spaces {
            for &b in &spaces {
                let mid = convert_space(sample, a, b);
                let back = convert_space(mid, b, a);
                assert!(
                    (back.r - sample.r).abs() < 1e-5
                        && (back.g - sample.g).abs() < 1e-5
                        && (back.b - sample.b).abs() < 1e-5,
                    "round-trip {a:?} -> {b:?} -> {a:?} drifted: {back:?}"
                );
            }
        }
    }

    #[test]
    fn oklab_oklch_and_white_balance_invariants() {
        let sample = LinearRgb::new(0.65, 0.18, 0.44);
        let lab = Oklab::from_linear_srgb(sample);
        let lch = lab.to_oklch();
        let back_lab = lch.to_oklab();
        let back = back_lab.to_linear_srgb();
        assert!(
            (back.r - sample.r).abs() < 1e-5
                && (back.g - sample.g).abs() < 1e-5
                && (back.b - sample.b).abs() < 1e-5
        );

        // D65 neutral white balance is exact identity.
        assert_eq!(white_balance(6500.0, 0.0), IDENTITY);
        let warm = white_balance(8000.0, 0.0).apply(LinearRgb::new(0.5, 0.5, 0.5));
        assert!(warm.r > warm.b, "higher kelvin should warm neutral gray");

        // Perceptual identity is exact no-op; lightness shifts grey neutrally.
        assert_eq!(PerceptualAdjust::default().apply(sample), sample);
        let lighter_gray = PerceptualAdjust {
            lightness: 0.15,
            ..PerceptualAdjust::default()
        }
        .apply(LinearRgb::new(0.2, 0.2, 0.2));
        assert!(lighter_gray.r > 0.2);
        assert_eq!(lighter_gray.r, lighter_gray.g);
        assert_eq!(lighter_gray.g, lighter_gray.b);
    }
}
