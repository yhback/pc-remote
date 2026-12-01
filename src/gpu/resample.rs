//! 영상을 창 크기에 맞게 줄이거나 늘일 때 쓰는 선명한 크기 조절(Lanczos).
//!
//! 비디오 프로세서의 기본 크기 조절은 쌍선형이라, 원격 화면(예: 3264x1836)을 더 작은 창이나 전체 화면(예: 2560x1440)에
//! 맞추면 글자 가장자리가 뿌옇게 보인다. 여기서는 픽셀 셰이더로 가로, 세로를 따로(두 번에 나눠) Lanczos 3로 조절한다.
//! 줄일 때는 줄이는 비율만큼 커널을 넓혀 잔무늬(앨리어싱) 없이 선명하게 줄인다.

use super::common::{create_texture, texture_desc};
use anyhow::{Context, Result, anyhow, bail};
use windows::Win32::Graphics::Direct3D::Fxc::D3DCompile;
use windows::Win32::Graphics::Direct3D::{D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST, ID3DBlob, ID3DInclude};
use windows::Win32::Graphics::Direct3D11::{
    D3D11_BIND_CONSTANT_BUFFER, D3D11_BIND_RENDER_TARGET, D3D11_BIND_SHADER_RESOURCE, D3D11_BUFFER_DESC, D3D11_CULL_NONE,
    D3D11_FILL_SOLID, D3D11_RASTERIZER_DESC, D3D11_USAGE_DEFAULT, D3D11_VIEWPORT, ID3D11Buffer, ID3D11ClassLinkage,
    ID3D11DepthStencilView, ID3D11Device, ID3D11DeviceContext, ID3D11InputLayout, ID3D11PixelShader, ID3D11RasterizerState,
    ID3D11RenderTargetView, ID3D11ShaderResourceView, ID3D11Texture2D, ID3D11VertexShader,
};
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM;
use windows::core::{BOOL, PCSTR, s};

const HLSL: &str = r#"
cbuffer C : register(b0) {
    int2 off;      // 이 단계 출력 안에서 그림이 시작하는 자리(뒤쪽 버퍼에서는 띠를 뺀 만큼)
    float ratio;   // 원본 길이 / 출력 길이
    float radius;  // Lanczos 날개 수
    int axis;      // 0 가로, 1 세로
    int srclen;    // 원본 길이(조절하는 방향)
    float amount;  // 선명하게 더하는 정도(0이면 Lanczos 그대로)
    int pad;
};
Texture2D<float4> src : register(t0);

float4 vs(uint id : SV_VertexID) : SV_Position {
    float2 uv = float2((id << 1) & 2, id & 2);
    return float4(uv * float2(2, -2) + float2(-1, 1), 0, 1);
}

float lanczos(float x, float a) {
    x = abs(x);
    if (x < 1e-4) return 1.0;
    if (x >= a) return 0.0;
    float px = 3.14159265 * x;
    return a * sin(px) * sin(px / a) / (px * px);
}

float4 ps(float4 pos : SV_Position) : SV_Target {
    int2 o = int2(pos.xy) - off;
    float s = max(ratio, 1.0);
    int along = (axis == 0) ? o.x : o.y;
    float c = (along + 0.5) * ratio;
    int lo = (int)floor(c - radius * s);
    int hi = (int)ceil(c + radius * s);
    float4 acc = 0;
    float wsum = 0;
    float4 blur = 0;   // 같은 자리를 흐리게 본 값(선명하게 더할 때 빼서 가장자리만 살린다)
    float bsum = 0;
    float sig = 0.9 * s;
    [loop]
    for (int i = lo; i < hi; i++) {
        float d = (i + 0.5) - c;
        float w = lanczos(d / s, radius);
        int k = clamp(i, 0, srclen - 1);
        int2 p = (axis == 0) ? int2(k, o.y) : int2(o.x, k);
        float4 v = src.Load(int3(p, 0));
        acc += w * v;
        wsum += w;
        if (amount > 0) {
            float g = exp(-0.5 * d * d / (sig * sig));
            blur += g * v;
            bsum += g;
        }
    }
    float4 sharp = acc / wsum;
    if (amount > 0) sharp += amount * (sharp - blur / bsum);
    return saturate(sharp);
}
"#;

#[repr(C)]
#[derive(Clone, Copy)]
struct Consts {
    off: [i32; 2],
    ratio: f32,
    radius: f32,
    axis: i32,
    srclen: i32,
    amount: f32,
    pad: i32,
}

/// 크기 조절 한 단계를 그리는 셰이더 한 벌.
pub struct Resampler {
    vs: ID3D11VertexShader,
    ps: ID3D11PixelShader,
    cb: ID3D11Buffer,
    rast: ID3D11RasterizerState,
}

fn compile(entry: PCSTR, target: PCSTR) -> Result<Vec<u8>> {
    let mut code: Option<ID3DBlob> = None;
    let mut errors: Option<ID3DBlob> = None;
    let r = unsafe {
        D3DCompile(
            HLSL.as_ptr() as *const _,
            HLSL.len(),
            PCSTR::null(),
            None,
            None::<&ID3DInclude>,
            entry,
            target,
            0,
            0,
            &mut code,
            Some(&mut errors),
        )
    };
    if let Err(e) = r {
        let msg = errors
            .map(|b| unsafe { String::from_utf8_lossy(std::slice::from_raw_parts(b.GetBufferPointer() as *const u8, b.GetBufferSize())).to_string() })
            .unwrap_or_default();
        bail!("셰이더를 컴파일하지 못했습니다: {e} {msg}");
    }
    let blob = code.ok_or_else(|| anyhow!("셰이더 결과가 없습니다"))?;
    Ok(unsafe { std::slice::from_raw_parts(blob.GetBufferPointer() as *const u8, blob.GetBufferSize()).to_vec() })
}

impl Resampler {
    pub fn new(device: &ID3D11Device) -> Result<Self> {
        let vs_bytes = compile(s!("vs"), s!("vs_5_0"))?;
        let ps_bytes = compile(s!("ps"), s!("ps_5_0"))?;
        unsafe {
            let mut vs = None;
            device.CreateVertexShader(&vs_bytes, None::<&ID3D11ClassLinkage>, Some(&mut vs)).context("CreateVertexShader")?;
            let mut ps = None;
            device.CreatePixelShader(&ps_bytes, None::<&ID3D11ClassLinkage>, Some(&mut ps)).context("CreatePixelShader")?;
            let desc = D3D11_BUFFER_DESC {
                ByteWidth: std::mem::size_of::<Consts>() as u32,
                Usage: D3D11_USAGE_DEFAULT,
                BindFlags: D3D11_BIND_CONSTANT_BUFFER.0 as u32,
                ..Default::default()
            };
            let mut cb = None;
            device.CreateBuffer(&desc, None, Some(&mut cb)).context("CreateBuffer(상수)")?;
            let rdesc = D3D11_RASTERIZER_DESC {
                FillMode: D3D11_FILL_SOLID,
                CullMode: D3D11_CULL_NONE,
                DepthClipEnable: BOOL(1),
                ..Default::default()
            };
            let mut rast = None;
            device.CreateRasterizerState(&rdesc, Some(&mut rast)).context("CreateRasterizerState")?;
            Ok(Resampler {
                vs: vs.ok_or_else(|| anyhow!("정점 셰이더가 없습니다"))?,
                ps: ps.ok_or_else(|| anyhow!("픽셀 셰이더가 없습니다"))?,
                cb: cb.ok_or_else(|| anyhow!("상수 버퍼가 없습니다"))?,
                rast: rast.ok_or_else(|| anyhow!("래스터라이저 상태가 없습니다"))?,
            })
        }
    }

    /// 한 방향으로 크기를 조절해 `dst` 안의 `area`(x, y, 가로, 세로)에 그린다.
    /// `axis` 0이면 가로, 1이면 세로. `src_len`은 그 방향의 원본 길이. `amount`는 선명하게 더하는 정도(0이면 그대로).
    pub fn pass(
        &self,
        ctx: &ID3D11DeviceContext,
        src: &ID3D11ShaderResourceView,
        dst: &ID3D11RenderTargetView,
        area: (i32, i32, i32, i32),
        axis: i32,
        src_len: u32,
        amount: f32,
    ) {
        let (x, y, w, h) = area;
        let out_len = if axis == 0 { w } else { h }.max(1) as f32;
        let c = Consts { off: [x, y], ratio: src_len as f32 / out_len, radius: 3.0, axis, srclen: src_len as i32, amount, pad: 0 };
        let vp = D3D11_VIEWPORT { TopLeftX: x as f32, TopLeftY: y as f32, Width: w as f32, Height: h as f32, MinDepth: 0.0, MaxDepth: 1.0 };
        unsafe {
            ctx.UpdateSubresource(&self.cb, 0, None, &c as *const Consts as *const _, 0, 0);
            ctx.OMSetRenderTargets(Some(&[Some(dst.clone())]), None::<&ID3D11DepthStencilView>);
            ctx.RSSetViewports(Some(&[vp]));
            ctx.RSSetState(&self.rast);
            ctx.IASetInputLayout(None::<&ID3D11InputLayout>);
            ctx.IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
            ctx.VSSetShader(&self.vs, None);
            ctx.PSSetShader(&self.ps, None);
            ctx.PSSetConstantBuffers(0, Some(&[Some(self.cb.clone())]));
            ctx.PSSetShaderResources(0, Some(&[Some(src.clone())]));
            ctx.Draw(3, 0);
            // 다음에 이 텍스처를 비디오 프로세서가 쓰거나 다른 단계가 그릴 수 있게 묶음을 푼다.
            ctx.PSSetShaderResources(0, Some(&[None]));
            ctx.OMSetRenderTargets(Some(&[None]), None::<&ID3D11DepthStencilView>);
        }
    }
}

/// 비디오 프로세서가 그리고 셰이더가 읽는 BGRA 텍스처와, 셰이더가 그리고 읽는 중간 텍스처.
pub struct Target {
    pub tex: ID3D11Texture2D,
    pub srv: ID3D11ShaderResourceView,
    pub rtv: ID3D11RenderTargetView,
}

impl Target {
    pub fn new(device: &ID3D11Device, w: u32, h: u32) -> Result<Self> {
        let desc = texture_desc(w, h, DXGI_FORMAT_B8G8R8A8_UNORM, (D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_SHADER_RESOURCE.0) as u32);
        let tex = create_texture(device, &desc)?;
        let (mut srv, mut rtv) = (None, None);
        unsafe {
            device.CreateShaderResourceView(&tex, None, Some(&mut srv)).context("CreateShaderResourceView")?;
            device.CreateRenderTargetView(&tex, None, Some(&mut rtv)).context("CreateRenderTargetView")?;
        }
        Ok(Target {
            tex,
            srv: srv.ok_or_else(|| anyhow!("셰이더 리소스 뷰가 없습니다"))?,
            rtv: rtv.ok_or_else(|| anyhow!("렌더 타깃 뷰가 없습니다"))?,
        })
    }
}
