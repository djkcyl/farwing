Texture2D<float4> desktop : register(t0);
Texture2D<float4> pointer_shape : register(t1);
SamplerState filtering : register(s0);
cbuffer Params : register(b0) {
    float4 params; // rotation, conversion mode, SDR white scale, HDR peak nits
    float4 pointer_rect; // top-left and shape size, in desktop pixels
    float4 pointer_meta; // desktop size, DDA shape kind, visible
}
cbuffer MaskParams : register(b1) {
    float4 mask_meta; // rect count (0..=32), style (0=DarkPrivacy, 1=Mosaic, 2=SolidBlack), desktop_w, desktop_h
    float4 mask_hover; // x: hovered rect index (-1 if none), y/z: reserved, w: hover active (0 or 1)
    float4 mask_rects[32]; // (left, top, right, bottom) in normalized [0, 1] desktop coordinates
}
struct Pixel { float4 position : SV_POSITION; float2 uv : TEXCOORD0; };
Pixel vs_main(uint id : SV_VertexID) {
    Pixel p;
    p.uv = float2((id << 1) & 2, id & 2);
    p.position = float4(p.uv.x * 2.0 - 1.0, 1.0 - p.uv.y * 2.0, 0.0, 1.0);
    return p;
}
float gamma_sdr(float x) {
    // Use a branch: an inactive sqrt/pow must not poison the linear segment.
    if (x < .0031308) return 12.92*x;
    return 1.13005*sqrt(max(x-.00228,0.0))-.13448*x+.005719;
}
float3 to_sdr(float3 v) {return float3(gamma_sdr(v.r),gamma_sdr(v.g),gamma_sdr(v.b));}
float inverse_srgb(float x) { if(x<=.04045) return x/12.92; return pow((x+.055)/1.055,2.4); }
float3 linear_srgb(float3 v) {return float3(inverse_srgb(v.r),inverse_srgb(v.g),inverse_srgb(v.b));}
float hable(float x) { return (x*(.15*x+.05)+.004)/(x*(.15*x+.5)+.06)-.02/.3; }
float2 rotated_uv(float2 uv) {
    if (params.x==2.0) return float2(uv.y,1.0-uv.x);
    if (params.x==3.0) return 1.0-uv;
    if (params.x==4.0) return float2(1.0-uv.y,uv.x);
    return uv;
}
float3 convert_color(float3 rgb) {
    if (params.y==1.0) {
        rgb=saturate(rgb/max(params.z,0.0001));
        rgb=to_sdr(rgb);
    } else if (params.y==2.0) {
        float peak=(params.w>0.0 && params.w<=10000.0) ? params.w : 1000.0;
        float maximum=max(max(rgb.r,rgb.g),rgb.b);
        if (maximum>0.0 && isfinite(maximum)) rgb *= hable(maximum)/(maximum*hable(max(peak/80.0,1.0)));
        else rgb=0.0;
        rgb=to_sdr(saturate(rgb));
    } else if (params.y==3.0) {
        rgb=linear_srgb(saturate(rgb))*params.z;
    }
    return rgb;
}
float4 ps_main(Pixel p) : SV_TARGET {
    float2 uv=rotated_uv(p.uv);
    float3 rgb=convert_color(desktop.Sample(filtering,uv).rgb);

    // Remote Assistance sensitive-window GPU mask (applied in post-rotation desktop UV space).
    uint mask_count=(uint)min(max(mask_meta.x,0.0),32.0);
    if (mask_count>0) {
        bool masked=false;
        uint hit_idx=0;
        float4 hit_rect=float4(0.0,0.0,1.0,1.0);
        [loop]
        for (uint i=0; i<mask_count; ++i) {
            float4 r=mask_rects[i];
            if (p.uv.x>=r.x && p.uv.y>=r.y && p.uv.x<=r.z && p.uv.y<=r.w) {
                masked=true;
                hit_idx=i;
                hit_rect=r;
                break;
            }
        }
        if (masked) {
            float2 desk=max(mask_meta.zw,float2(1.0,1.0));
            float2 px=p.uv*desk;
            float style=mask_meta.y;
            float3 masked_sdr;
            if (style>=1.5) {
                // Style 2: SolidBlack
                masked_sdr=float3(0.039,0.051,0.071);
            } else if (style>=0.5) {
                // Style 1: Mosaic (28x28 coarse blocks, clamped inside rect, dimmed for privacy)
                float block=28.0;
                float2 cell=(floor(px/block)+0.5)*block/desk;
                float2 clamped_uv=clamp(cell,hit_rect.xy+0.5/desk,hit_rect.zw-0.5/desk);
                float3 sampled=convert_color(desktop.Sample(filtering,rotated_uv(clamped_uv)).rgb);
                if (params.y>=3.0) sampled=to_sdr(saturate(sampled/max(params.z,0.0001)));
                masked_sdr=saturate(sampled*0.62+float3(0.03,0.04,0.06));
            } else {
                // Style 0: DarkPrivacy (deep slate + subtle diagonal hatch + crisp border)
                float2 dmin=(p.uv-hit_rect.xy)*desk;
                float2 dmax=(hit_rect.zw-p.uv)*desk;
                float edge=min(min(dmin.x,dmin.y),min(dmax.x,dmax.y));
                float diag=fmod(px.x+px.y,18.0);
                if (edge<2.0) {
                    masked_sdr=float3(0.204,0.278,0.376);
                } else if (diag<2.0) {
                    masked_sdr=float3(0.110,0.145,0.200);
                } else {
                    masked_sdr=float3(0.075,0.098,0.133);
                }
            }
            // Hover prohibition indicator: subtle warning border + centered no-entry emblem
            if (mask_hover.w>0.5 && abs((float)hit_idx-mask_hover.x)<0.25) {
                float2 rmin=hit_rect.xy*desk;
                float2 rmax=hit_rect.zw*desk;
                float2 rsize=rmax-rmin;
                float2 dmin=px-rmin;
                float2 dmax=rmax-px;
                float edge=min(min(dmin.x,dmin.y),min(dmax.x,dmax.y));
                if (edge<2.0) {
                    masked_sdr=lerp(masked_sdr,float3(0.88,0.35,0.40),0.90);
                }
                float min_dim=min(rsize.x,rsize.y);
                if (min_dim>=40.0) {
                    float2 center=0.5*(rmin+rmax);
                    float2 q=px-center;
                    float dist=length(q);
                    float badge_r=clamp(min_dim*0.14,15.0,34.0);
                    float icon_r=badge_r*0.54;
                    float stroke=max(icon_r*0.20,2.2);
                    float bg_alpha=1.0-smoothstep(badge_r-1.0,badge_r+0.5,dist);
                    if (bg_alpha>0.001) {
                        masked_sdr=lerp(masked_sdr,float3(0.08,0.10,0.14),bg_alpha*0.88);
                        float rim=smoothstep(badge_r-2.0,badge_r-1.0,dist)*(1.0-smoothstep(badge_r-0.5,badge_r+0.5,dist));
                        masked_sdr=lerp(masked_sdr,float3(0.88,0.35,0.40),rim*0.70);
                    }
                    float ring_d=abs(dist-icon_r)-stroke*0.5;
                    float slash_d=max(abs(q.x-q.y)*0.70710678-stroke*0.5,dist-icon_r);
                    float sym_alpha=1.0-smoothstep(-0.75,0.75,min(ring_d,slash_d));
                    if (sym_alpha>0.001) {
                        masked_sdr=lerp(masked_sdr,float3(0.95,0.43,0.47),sym_alpha);
                    }
                }
            }
            if (params.y>=3.0) {
                rgb=linear_srgb(masked_sdr)*params.z;
            } else {
                rgb=masked_sdr;
            }
        }
    }

    float2 pointer_pixel=p.uv*pointer_meta.xy-pointer_rect.xy;
    if (pointer_meta.w>0.5 && all(pointer_pixel>=0.0) && all(pointer_pixel<pointer_rect.zw)) {
        float4 shape=pointer_shape.Load(int3(int2(pointer_pixel),0));
        // HDR desktop and SDR cursor share the same linear scRGB workspace.
        // Logic masks still act on the displayed SDR cursor representation.
        bool hdr=params.y>=3.0;
        float3 untouched=rgb;
        if (hdr) rgb=to_sdr(saturate(rgb/max(params.z,.0001)));
        uint3 dest=(uint3)round(saturate(rgb)*255.0);
        if (pointer_meta.z==1.0) {
            uint and_mask=shape.r>0.5 ? 255 : 0;
            uint xor_mask=shape.g>0.5 ? 255 : 0;
            if(hdr && and_mask==255 && xor_mask==0) return float4(untouched,1.0);
            rgb=float3((dest & and_mask) ^ xor_mask)/255.0;
        } else if (pointer_meta.z==4.0) {
            rgb=shape.a>0.5 ? float3(dest ^ (uint3)round(shape.rgb*255.0))/255.0 : shape.rgb;
        } else {
            if (hdr) {
                // Keep masked or untouched HDR highlights before alpha composition.
                return float4(lerp(untouched,linear_srgb(shape.rgb)*params.z,shape.a),1.0);
            }
            rgb=lerp(rgb,shape.rgb,shape.a);
        }
        if(hdr) rgb=linear_srgb(saturate(rgb))*params.z;
    }
    return float4(rgb,1.0);
}
