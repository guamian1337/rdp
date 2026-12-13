#define COBJMACROS
#include <d3d11.h>
#include <stdint.h>
#include <stdlib.h>
#include <string.h>

#include <libavcodec/avcodec.h>
#include <libavutil/avutil.h>
#include <libavutil/buffer.h>
#include <libavutil/error.h>
#include <libavutil/frame.h>
#include <libavutil/hwcontext.h>
#include <libavutil/hwcontext_d3d11va.h>
#include <libavutil/pixfmt.h>

typedef struct FfmpegH264Ctx {
    AVCodecContext* codec_ctx;
    AVBufferRef* hw_device_ctx;
    ID3D10Multithread* d3d10_mt;
    AVPacket* pkt;
    AVFrame* frame;
    AVFrame* sw_frame;
} FfmpegH264Ctx;

/* {9B7E4E00-342C-4106-A19F-4F2704F689F0} */
static const GUID kIID_ID3D10Multithread = {
    0x9b7e4e00, 0x342c, 0x4106, { 0xa1, 0x9f, 0x4f, 0x27, 0x04, 0xf6, 0x89, 0xf0 }
};

static void d3d11_lock(void* lock_ctx) {
    if (lock_ctx) {
        ID3D10Multithread_Enter((ID3D10Multithread*)lock_ctx);
    }
}

static void d3d11_unlock(void* lock_ctx) {
    if (lock_ctx) {
        ID3D10Multithread_Leave((ID3D10Multithread*)lock_ctx);
    }
}

typedef struct FfmpegDecodedFrame {
    int width;
    int height;
    int format; /* 0 = YUV420P, 1 = NV12 */
    const uint8_t* data[3];
    int linesize[3];
} FfmpegDecodedFrame;

typedef struct FfmpegD3d11Frame {
    int width;
    int height;
    uint32_t subresource_index;
    void* texture_ptr;
    void* av_frame_ref;
} FfmpegD3d11Frame;

static enum AVPixelFormat get_d3d11_format(AVCodecContext* ctx, const enum AVPixelFormat* pix_fmts) {
    for (const enum AVPixelFormat* p = pix_fmts; *p != AV_PIX_FMT_NONE; p++) {
        if (*p == AV_PIX_FMT_D3D11) {
            if (ctx->hw_device_ctx && !ctx->hw_frames_ctx) {
                AVBufferRef* frames_ref = NULL;
                if (avcodec_get_hw_frames_parameters(ctx, ctx->hw_device_ctx, AV_PIX_FMT_D3D11, &frames_ref) >= 0 && frames_ref) {
                    AVHWFramesContext* frames_ctx = (AVHWFramesContext*)frames_ref->data;
                    AVD3D11VAFramesContext* d3d_frames = (AVD3D11VAFramesContext*)frames_ctx->hwctx;
                    d3d_frames->BindFlags |= D3D11_BIND_SHADER_RESOURCE;
                    if (av_hwframe_ctx_init(frames_ref) >= 0) {
                        ctx->hw_frames_ctx = frames_ref;
                    } else {
                        av_buffer_unref(&frames_ref);
                    }
                }
            }
            return *p;
        }
    }
    return pix_fmts[0];
}

FfmpegH264Ctx* ffmpeg_h264_create(int prefer_hw_d3d11, void* d3d11_device) {
    const AVCodec* codec = avcodec_find_decoder(AV_CODEC_ID_H264);
    if (!codec) {
        return NULL;
    }

    FfmpegH264Ctx* ctx = (FfmpegH264Ctx*)calloc(1, sizeof(FfmpegH264Ctx));
    if (!ctx) {
        return NULL;
    }

    ctx->codec_ctx = avcodec_alloc_context3(codec);
    ctx->pkt = av_packet_alloc();
    ctx->frame = av_frame_alloc();
    ctx->sw_frame = av_frame_alloc();
    if (!ctx->codec_ctx || !ctx->pkt || !ctx->frame || !ctx->sw_frame) {
        goto fail;
    }

    /* Low-latency slice threading: 1 packet in -> 1 frame out immediately.
     * RDP H.264 uses single-slice frames and D3D11VA hardware decoding uses hwaccel->decode_slice
     * without FF_THREAD_SLICE workers, so thread_count = 1 avoids idle slice-thread overhead. */
    ctx->codec_ctx->flags |= AV_CODEC_FLAG_LOW_DELAY;
    ctx->codec_ctx->flags2 |= AV_CODEC_FLAG2_FAST;
    ctx->codec_ctx->thread_type = FF_THREAD_SLICE;
    ctx->codec_ctx->thread_count = 1;

    if (prefer_hw_d3d11 && d3d11_device != NULL) {
        AVBufferRef* hw_ref = av_hwdevice_ctx_alloc(AV_HWDEVICE_TYPE_D3D11VA);
        if (hw_ref) {
            AVHWDeviceContext* hw_ctx = (AVHWDeviceContext*)hw_ref->data;
            AVD3D11VADeviceContext* d3d_ctx = (AVD3D11VADeviceContext*)hw_ctx->hwctx;
            ID3D11Device* dev = (ID3D11Device*)d3d11_device;
            ID3D11Device_AddRef(dev);
            d3d_ctx->device = dev;

            ID3D10Multithread* mt = NULL;
            if (SUCCEEDED(ID3D11Device_QueryInterface(dev, &kIID_ID3D10Multithread, (void**)&mt)) && mt) {
                ID3D10Multithread_SetMultithreadProtected(mt, TRUE);
                ctx->d3d10_mt = mt;
                d3d_ctx->lock_ctx = mt;
                d3d_ctx->lock = d3d11_lock;
                d3d_ctx->unlock = d3d11_unlock;
            }

            if (av_hwdevice_ctx_init(hw_ref) >= 0) {
                ctx->hw_device_ctx = hw_ref;
                ctx->codec_ctx->hw_device_ctx = av_buffer_ref(hw_ref);
                ctx->codec_ctx->get_format = get_d3d11_format;
            } else {
                av_buffer_unref(&hw_ref);
            }
        }
    }

    if (avcodec_open2(ctx->codec_ctx, codec, NULL) < 0) {
        /* If D3D11VA open failed, retry CPU-only cleanly. */
        if (ctx->hw_device_ctx) {
            av_buffer_unref(&ctx->codec_ctx->hw_device_ctx);
            av_buffer_unref(&ctx->hw_device_ctx);
            ctx->codec_ctx->get_format = NULL;
            if (avcodec_open2(ctx->codec_ctx, codec, NULL) < 0) {
                goto fail;
            }
        } else {
            goto fail;
        }
    }

    return ctx;

fail:
    if (ctx->sw_frame) av_frame_free(&ctx->sw_frame);
    if (ctx->frame) av_frame_free(&ctx->frame);
    if (ctx->pkt) av_packet_free(&ctx->pkt);
    if (ctx->hw_device_ctx) av_buffer_unref(&ctx->hw_device_ctx);
    if (ctx->codec_ctx) avcodec_free_context(&ctx->codec_ctx);
    if (ctx->d3d10_mt) ID3D10Multithread_Release(ctx->d3d10_mt);
    free(ctx);
    return NULL;
}

/* Returns:
 *   0 on success (frame populated in `out`, valid until next decode/reset/destroy)
 *   1 if decoder needs more input (EAGAIN)
 *  <0 on error
 */
int ffmpeg_h264_decode_yuv(
    FfmpegH264Ctx* ctx,
    const uint8_t* data,
    int len,
    FfmpegDecodedFrame* out
) {
    if (!ctx || !data || len <= 0 || !out) {
        return -1;
    }

    av_frame_unref(ctx->frame);
    av_frame_unref(ctx->sw_frame);

    ctx->pkt->data = (uint8_t*)data;
    ctx->pkt->size = len;

    int ret = avcodec_send_packet(ctx->codec_ctx, ctx->pkt);
    if (ret < 0) {
        return ret;
    }

    ret = avcodec_receive_frame(ctx->codec_ctx, ctx->frame);
    if (ret == AVERROR(EAGAIN)) {
        return 1;
    }
    if (ret < 0) {
        return ret;
    }

    AVFrame* src = ctx->frame;
    if (ctx->frame->format == AV_PIX_FMT_D3D11) {
        if (av_hwframe_transfer_data(ctx->sw_frame, ctx->frame, 0) < 0) {
            return -2;
        }
        src = ctx->sw_frame;
    }

    if (src->format == AV_PIX_FMT_YUV420P || src->format == AV_PIX_FMT_YUVJ420P) {
        out->format = 0;
        out->data[0] = src->data[0];
        out->data[1] = src->data[1];
        out->data[2] = src->data[2];
        out->linesize[0] = src->linesize[0];
        out->linesize[1] = src->linesize[1];
        out->linesize[2] = src->linesize[2];
    } else if (src->format == AV_PIX_FMT_NV12) {
        out->format = 1;
        out->data[0] = src->data[0];
        out->data[1] = src->data[1];
        out->data[2] = NULL;
        out->linesize[0] = src->linesize[0];
        out->linesize[1] = src->linesize[1];
        out->linesize[2] = 0;
    } else {
        return -3;
    }

    out->width = src->width;
    out->height = src->height;
    return 0;
}

/* Returns:
 *   0 on success (D3D11 texture AddRef'd in `out->texture_ptr`; caller must Release)
 *   1 if hw_device_ctx is inactive, EAGAIN, or frame is not AV_PIX_FMT_D3D11
 *  <0 on error
 */
int ffmpeg_h264_decode_d3d11(
    FfmpegH264Ctx* ctx,
    const uint8_t* data,
    int len,
    FfmpegD3d11Frame* out
) {
    if (!ctx || !ctx->hw_device_ctx || !data || len <= 0 || !out) {
        return 1;
    }

    av_frame_unref(ctx->frame);
    ctx->pkt->data = (uint8_t*)data;
    ctx->pkt->size = len;

    int ret = avcodec_send_packet(ctx->codec_ctx, ctx->pkt);
    if (ret < 0) {
        return ret;
    }

    ret = avcodec_receive_frame(ctx->codec_ctx, ctx->frame);
    if (ret == AVERROR(EAGAIN)) {
        return 1;
    }
    if (ret < 0) {
        return ret;
    }

    if (ctx->frame->format != AV_PIX_FMT_D3D11) {
        return 1;
    }

    ID3D11Texture2D* tex = (ID3D11Texture2D*)ctx->frame->data[0];
    uint32_t subresource = (uint32_t)(intptr_t)ctx->frame->data[1];
    if (!tex) {
        return -1;
    }

    ID3D11Texture2D_AddRef(tex);
    out->width = ctx->frame->width;
    out->height = ctx->frame->height;
    out->subresource_index = subresource;
    out->texture_ptr = (void*)tex;
    out->av_frame_ref = (void*)av_frame_clone(ctx->frame);
    return 0;
}

void ffmpeg_h264_release_d3d11_frame(void* av_frame_ref) {
    AVFrame* f = (AVFrame*)av_frame_ref;
    if (f) {
        av_frame_free(&f);
    }
}

void ffmpeg_h264_reset(FfmpegH264Ctx* ctx) {
    if (ctx && ctx->codec_ctx) {
        avcodec_flush_buffers(ctx->codec_ctx);
    }
}

void ffmpeg_h264_destroy(FfmpegH264Ctx* ctx) {
    if (!ctx) {
        return;
    }
    if (ctx->sw_frame) av_frame_free(&ctx->sw_frame);
    if (ctx->frame) av_frame_free(&ctx->frame);
    if (ctx->pkt) av_packet_free(&ctx->pkt);
    if (ctx->hw_device_ctx) av_buffer_unref(&ctx->hw_device_ctx);
    if (ctx->codec_ctx) avcodec_free_context(&ctx->codec_ctx);
    if (ctx->d3d10_mt) ID3D10Multithread_Release(ctx->d3d10_mt);
    free(ctx);
}
