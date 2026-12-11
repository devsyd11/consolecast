// Thin C layer over chiaki-ng's libchiaki so the Rust side never has to know
// the layout of ChiakiSession / ChiakiRegist (big structs full of platform
// types). Rust only sees the small, flat API declared in lb_shim.h.
//
// SPDX-License-Identifier: AGPL-3.0-only (links libchiaki, AGPL-3.0)

#include "lb_shim.h"

#include <chiaki/common.h>
#include <chiaki/log.h>
#include <chiaki/opusdecoder.h>
#include <chiaki/regist.h>
#include <chiaki/session.h>

#include <stdlib.h>
#include <string.h>

// Atomic swap of the IDR flag: InterlockedExchange on Windows (cl.exe has no
// usable <stdatomic.h>), the GCC/Clang builtin elsewhere (macOS).
#ifdef _WIN32
#ifndef WIN32_LEAN_AND_MEAN
#define WIN32_LEAN_AND_MEAN
#endif
#include <windows.h>
typedef volatile LONG lb_flag;
#define LB_XCHG(p, v) InterlockedExchange((p), (v))
#else
typedef volatile int lb_flag;
#define LB_XCHG(p, v) __atomic_exchange_n((p), (v), __ATOMIC_SEQ_CST)
#endif

#define LB_LOG_MASK (CHIAKI_LOG_INFO | CHIAKI_LOG_WARNING | CHIAKI_LOG_ERROR)

int lb_init(void)
{
	return (int)chiaki_lib_init();
}

const char *lb_error_string(int code)
{
	return chiaki_error_string((ChiakiErrorCode)code);
}

const char *lb_quit_reason_string(int reason)
{
	return chiaki_quit_reason_string((ChiakiQuitReason)reason);
}

/* ------------------------------------------------------------------ */
/* Registration (pairing with the PIN from Settings > Remote Play)    */
/* ------------------------------------------------------------------ */

typedef struct
{
	lb_registered *out;
	int result; // 0 = success, 1 = failed, 2 = canceled
} RegistCtx;

static void regist_cb(ChiakiRegistEvent *event, void *user)
{
	RegistCtx *ctx = user;
	switch(event->type)
	{
		case CHIAKI_REGIST_EVENT_TYPE_FINISHED_SUCCESS:
		{
			ChiakiRegisteredHost *h = event->registered_host;
			memcpy(ctx->out->regist_key, h->rp_regist_key, sizeof(ctx->out->regist_key));
			memcpy(ctx->out->rp_key, h->rp_key, sizeof(ctx->out->rp_key));
			memcpy(ctx->out->mac, h->server_mac, sizeof(ctx->out->mac));
			memset(ctx->out->nickname, 0, sizeof(ctx->out->nickname));
			strncpy(ctx->out->nickname, h->server_nickname, sizeof(ctx->out->nickname) - 1);
			ctx->result = 0;
			break;
		}
		case CHIAKI_REGIST_EVENT_TYPE_FINISHED_CANCELED:
			ctx->result = 2;
			break;
		default:
			ctx->result = 1;
			break;
	}
}

int lb_regist(const char *host, const uint8_t account_id[8], uint32_t pin, int ps5,
		lb_log_cb log_cb, void *log_user, lb_registered *out)
{
	ChiakiLog log;
	chiaki_log_init(&log, LB_LOG_MASK, (ChiakiLogCb)log_cb, log_user);

	ChiakiRegistInfo info;
	memset(&info, 0, sizeof(info));
	// PS4s on system software 7.0 or later pair with the account id, like a PS5.
	info.target = ps5 ? CHIAKI_TARGET_PS5_1 : CHIAKI_TARGET_PS4_10;
	info.host = host;
	info.broadcast = false;
	info.psn_online_id = NULL; // the account id is enough for PS5 and PS4 7.0+
	memcpy(info.psn_account_id, account_id, CHIAKI_PSN_ACCOUNT_ID_SIZE);
	info.pin = pin;
	info.console_pin = 0;
	info.holepunch_info = NULL;
	info.rudp = NULL;

	RegistCtx ctx = { out, 1 };
	ChiakiRegist regist;
	ChiakiErrorCode err = chiaki_regist_start(&regist, &log, &info, regist_cb, &ctx);
	if(err != CHIAKI_ERR_SUCCESS)
		return -(int)err - 1;
	chiaki_regist_fini(&regist); // joins the worker thread, so ctx is final
	return ctx.result;
}

/* ------------------------------------------------------------------ */
/* Streaming session                                                   */
/* ------------------------------------------------------------------ */

struct lb_session
{
	ChiakiSession session;
	ChiakiLog log;
	ChiakiOpusDecoder opus;
	lb_callbacks cb;
	uint32_t channels;
	bool started;
	// Set by lb_session_request_idr from any thread; consumed in video_cb.
	// libchiaki's connection to the PS5 (takion) only exists while video is
	// flowing, so the request is only safe to send from the video thread
	// itself - the same place libchiaki sends its own IDR requests from.
	lb_flag idr_wanted;
};

static bool video_cb(uint8_t *buf, size_t buf_size, int32_t frames_lost, bool frame_recovered, void *user)
{
	lb_session *s = user;
	bool want_idr = false;
	if(s->cb.video)
		want_idr = s->cb.video(buf, buf_size, frames_lost, frame_recovered, s->cb.user);
	if(LB_XCHG(&s->idr_wanted, 0) || want_idr)
		chiaki_session_request_idr(&s->session);
	return true;
}

static void audio_settings_cb(uint32_t channels, uint32_t rate, void *user)
{
	lb_session *s = user;
	s->channels = channels;
	if(s->cb.audio_settings)
		s->cb.audio_settings(channels, rate, s->cb.user);
}

static void audio_frame_cb(int16_t *buf, size_t samples_per_channel, void *user)
{
	lb_session *s = user;
	if(s->cb.audio && s->channels)
		s->cb.audio(buf, samples_per_channel * s->channels, s->cb.user);
}

static void event_cb(ChiakiEvent *event, void *user)
{
	lb_session *s = user;
	if(!s->cb.event)
		return;
	switch(event->type)
	{
		case CHIAKI_EVENT_CONNECTED:
			s->cb.event(LB_EVENT_CONNECTED, 0, NULL, s->cb.user);
			break;
		case CHIAKI_EVENT_LOGIN_PIN_REQUEST:
			s->cb.event(LB_EVENT_LOGIN_PIN_REQUEST, 0, NULL, s->cb.user);
			break;
		case CHIAKI_EVENT_NICKNAME_RECEIVED:
			s->cb.event(LB_EVENT_NICKNAME, 0, event->server_nickname, s->cb.user);
			break;
		case CHIAKI_EVENT_QUIT:
			s->cb.event(LB_EVENT_QUIT, (int)event->quit.reason, event->quit.reason_str, s->cb.user);
			break;
		default:
			break;
	}
}

lb_session *lb_session_start(const lb_connect *c, const lb_callbacks *cb, int *err_out)
{
	lb_session *s = calloc(1, sizeof(lb_session));
	if(!s)
	{
		*err_out = CHIAKI_ERR_MEMORY;
		return NULL;
	}
	s->cb = *cb;
	chiaki_log_init(&s->log, LB_LOG_MASK, (ChiakiLogCb)cb->log, cb->user);

	ChiakiConnectInfo info;
	memset(&info, 0, sizeof(info));
	info.ps5 = c->ps5 != 0;
	info.host = c->host;
	memcpy(info.regist_key, c->regist_key, sizeof(info.regist_key));
	memcpy(info.morning, c->rp_key, sizeof(info.morning));
	memcpy(info.psn_account_id, c->account_id, sizeof(info.psn_account_id));
	info.video_profile.width = c->width;
	info.video_profile.height = c->height;
	info.video_profile.max_fps = c->fps;
	info.video_profile.bitrate = c->bitrate_kbps;
	info.video_profile.codec = CHIAKI_CODEC_H264;
	// Never silently drop below what we asked for: the UI checks the real
	// resolution of the incoming stream and warns instead.
	info.video_profile_auto_downgrade = false;
	info.enable_keyboard = false;
	info.enable_dualsense = false;
	info.auto_regist = false;
	info.holepunch_session = NULL;
	info.rudp_sock = NULL;
	info.packet_loss_max = 0.05;
	info.enable_idr_on_fec_failure = true;

	ChiakiErrorCode err = chiaki_session_init(&s->session, &info, &s->log);
	if(err != CHIAKI_ERR_SUCCESS)
	{
		*err_out = (int)err;
		free(s);
		return NULL;
	}

	chiaki_opus_decoder_init(&s->opus, &s->log);
	chiaki_opus_decoder_set_cb(&s->opus, audio_settings_cb, audio_frame_cb, s);
	ChiakiAudioSink sink;
	chiaki_opus_decoder_get_sink(&s->opus, &sink);
	chiaki_session_set_audio_sink(&s->session, &sink);
	chiaki_session_set_video_sample_cb(&s->session, video_cb, s);
	chiaki_session_set_event_cb(&s->session, event_cb, s);

	err = chiaki_session_start(&s->session);
	if(err != CHIAKI_ERR_SUCCESS)
	{
		*err_out = (int)err;
		chiaki_session_fini(&s->session);
		chiaki_opus_decoder_fini(&s->opus);
		free(s);
		return NULL;
	}
	s->started = true;
	*err_out = 0;
	return s;
}

void lb_session_request_idr(lb_session *s)
{
	// Never call chiaki_session_request_idr here: before the stream is up (or
	// after it ended) its takion mutexes don't exist and the process crashes
	// (an access violation in ntdll on Windows).
	if(s && s->started)
		LB_XCHG(&s->idr_wanted, 1);
}

void lb_session_stop(lb_session *s)
{
	if(!s)
		return;
	if(s->started)
	{
		chiaki_session_stop(&s->session);
		chiaki_session_join(&s->session);
	}
	chiaki_session_fini(&s->session);
	chiaki_opus_decoder_fini(&s->opus);
	free(s);
}
