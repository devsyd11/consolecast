#ifndef LB_SHIM_H
#define LB_SHIM_H

#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

/* Mirrors ChiakiLogLevel bits: 1 = error, 2 = warning, 4 = info. */
typedef void (*lb_log_cb)(int level, const char *msg, void *user);
// Returns true to ask the PS5 for a keyframe. Requested from the video thread
// itself, so it works even when the app's window isn't being drawn.
typedef bool (*lb_video_cb)(const uint8_t *buf, size_t size, int32_t frames_lost, bool recovered, void *user);
typedef void (*lb_audio_settings_cb)(uint32_t channels, uint32_t rate, void *user);
/* Interleaved signed 16-bit PCM; sample_count counts every channel's samples. */
typedef void (*lb_audio_cb)(const int16_t *pcm, size_t sample_count, void *user);
typedef void (*lb_event_cb)(int type, int quit_reason, const char *text, void *user);

enum
{
	LB_EVENT_CONNECTED = 1,
	LB_EVENT_QUIT = 2,
	LB_EVENT_LOGIN_PIN_REQUEST = 3,
	LB_EVENT_NICKNAME = 4,
};

typedef struct
{
	lb_log_cb log;
	lb_video_cb video;
	lb_audio_settings_cb audio_settings;
	lb_audio_cb audio;
	lb_event_cb event;
	void *user;
} lb_callbacks;

typedef struct
{
	char regist_key[16];
	uint8_t rp_key[16];
	char nickname[32];
	uint8_t mac[6];
} lb_registered;

typedef struct
{
	const char *host;
	char regist_key[16];
	uint8_t rp_key[16];
	uint8_t account_id[8];
	uint32_t width;
	uint32_t height;
	uint32_t fps;
	uint32_t bitrate_kbps;
	uint32_t ps5; /* 1 = PS5, 0 = PS4 */
} lb_connect;

typedef struct lb_session lb_session;

int lb_init(void);
const char *lb_error_string(int code);
const char *lb_quit_reason_string(int reason);

/* Blocking. 0 = paired, 1 = refused (wrong PIN / account), 2 = canceled, <0 = could not start. */
int lb_regist(const char *host, const uint8_t account_id[8], uint32_t pin, int ps5,
		lb_log_cb log_cb, void *log_user, lb_registered *out);

lb_session *lb_session_start(const lb_connect *c, const lb_callbacks *cb, int *err_out);
void lb_session_request_idr(lb_session *s);
/* Stops, waits for the session thread and frees. */
void lb_session_stop(lb_session *s);

#ifdef __cplusplus
}
#endif

#endif
