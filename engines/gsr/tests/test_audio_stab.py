"""Recorder stabilization fixtures. These never start the recorder or an audio server."""
import json
import shutil
import subprocess
import tempfile
import unittest
from pathlib import Path

from test_dynamic_audio import ENGINE, compile_fixture


@unittest.skipUnless(ENGINE and ENGINE.is_dir(), "set SHADOWLESS_GSR_SRC")
class AudioStabilityTests(unittest.TestCase):
    def fixture(self, source, sources, libraries, *args):
        with tempfile.TemporaryDirectory() as directory:
            executable = compile_fixture(directory, source.replace("ENGINE_SOURCE/", f"{ENGINE}/"),
                                         libraries, sources)
            result = subprocess.run([str(executable), directory, *args], capture_output=True,
                                    text=True, timeout=15, cwd=directory)
            self.assertEqual(result.returncode, 0, result.stderr)
            return result

    def test_stock_mixed_input_uses_one_pipewire_stream(self):
        self.fixture(r'''
#include "recorder/audio_input.h"
#include <assert.h>
int main(void) {
    gsr_audio_input inputs[] = {
        {.type = GSR_AUDIO_INPUT_TYPE_DEVICE},
        {.type = GSR_AUDIO_INPUT_TYPE_DEVICE},
        {.type = GSR_AUDIO_INPUT_TYPE_APPLICATION}
    };
    gsr_merged_audio_inputs merged = {.items = inputs, .num_items = 3};
    assert(!gsr_audio_inputs_should_use_amix(&merged));
    merged.num_items = 2;
    assert(gsr_audio_inputs_should_use_amix(&merged));
}
''', ['src/recorder/audio_input.c'], ['libavutil'])

    def test_stock_filename_does_not_add_a_collision_suffix(self):
        self.fixture(r'''
#include "ENGINE_SOURCE/src/recorder/muxer.c"
#include <assert.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
void gsr_get_date_str(char *out, size_t size) { snprintf(out, size, "fixed"); }
void gsr_get_date_only_str(char *out, size_t size) { snprintf(out, size, "fixed"); }
void gsr_get_time_only_str(char *out, size_t size) { snprintf(out, size, "fixed"); }
int create_directory_recursive(char *path) { (void)path; return 0; }
int main(int argc, char **argv) {
    char first[4096], second[4096], dynamic[4096], sidecar[4096 + sizeof(".markers.json")];
    unsetenv("SHADOWLESS_DYNAMIC_AUDIO");
    assert(gsr_create_new_recording_filepath_from_timestamp(first, sizeof(first), argv[1], "Replay", "mkv", false));
    FILE *file = fopen(first, "wb"); assert(file && fclose(file) == 0);
    assert(gsr_create_new_recording_filepath_from_timestamp(second, sizeof(second), argv[1], "Replay", "mkv", false));
    assert(!strcmp(first, second));
    setenv("SHADOWLESS_DYNAMIC_AUDIO", "1", 1);
    assert(gsr_create_new_recording_filepath_from_timestamp(dynamic, sizeof(dynamic), argv[1], "Replay", "mkv", false));
    assert(strstr(dynamic, "-1.mkv"));
    assert(unlink(first) == 0);
    snprintf(sidecar, sizeof(sidecar), "%s.markers.json", first);
    file = fopen(sidecar, "wb"); assert(file && fclose(file) == 0);
    assert(gsr_create_new_recording_filepath_from_timestamp(dynamic, sizeof(dynamic), argv[1], "Replay", "mkv", false));
    assert(strstr(dynamic, "-1.mkv"));
}
''', ['src/log.c'],
            ['libavformat', 'libavcodec', 'libavutil', 'libavfilter', 'libdrm', 'x11', 'xrandr'])

    def test_stock_encoder_replay_clock_and_packet_retention(self):
        self.fixture(r'''
#include "ENGINE_SOURCE/src/recorder/replay_save.c"
#include "utils.h"
#include <assert.h>

gsr_replay_buffer *gsr_replay_buffer_disk_create(const char *directory, double duration) {
    assert(0); return NULL;
}
void gsr_av_format_context_mark_packet_written(AVFormatContext *format) { assert(0); }

static void check_mode(bool dynamic) {
    gsr_encoder encoder;
    assert(gsr_encoder_init(&encoder, GSR_REPLAY_STORAGE_RAM, 20, 2.0, NULL, dynamic));
    const AVCodec *pcm = avcodec_find_encoder(AV_CODEC_ID_PCM_S16LE);
    AVCodecContext *codec = avcodec_alloc_context3(pcm);
    codec->sample_fmt = AV_SAMPLE_FMT_S16; codec->sample_rate = 48000;
    codec->time_base = (AVRational){1,48000};
    av_channel_layout_default(&codec->ch_layout, 2);
    assert(avcodec_open2(codec, pcm, NULL) == 0);

    AVFrame *frame = av_frame_alloc();
    frame->format = codec->sample_fmt; frame->sample_rate = codec->sample_rate;
    frame->nb_samples = 480; frame->pts = 120000;
    av_channel_layout_copy(&frame->ch_layout, &codec->ch_layout);
    assert(av_frame_get_buffer(frame, 0) == 0);
    memset(frame->data[0], 0, 480 * 4);
    assert(avcodec_send_frame(codec, frame) == 0);
    gsr_encoder_receive_packets(&encoder, codec, frame->pts, 1);
    gsr_replay_buffer_iterator start = {0,0};
    const AVPacket *packet = gsr_replay_buffer_iterator_get_packet(encoder.replay_buffer, start);
    assert(packet->pts == 120000);

    AVCodecContext video = {.time_base = {1,25}};
    gsr_audio_track track = {.codec_context = codec, .stream_index = 1};
    gsr_replay_save save = {.encoder = &encoder, .video_codec_context = &video,
        .cloned_replay_buffer = encoder.replay_buffer, .video_start_iterator = start, .video_pts_offset = 50};
    assert(replay_audio_pts_offset(&save, &track) == 96000);
    track.stream_index = 64;
    assert(replay_audio_pts_offset(&save, &track) == 96000);

    uint8_t data = 1;
    AVPacket later = {.data = &data, .size = 1, .pts = 9};
    assert(gsr_replay_buffer_append(encoder.replay_buffer, &later, clock_get_monotonic_seconds() + 3));
    packet = gsr_replay_buffer_iterator_get_packet(encoder.replay_buffer, start);
    assert(packet->pts == (dynamic ? 9 : 120000));
    av_frame_free(&frame); avcodec_free_context(&codec);
    gsr_encoder_deinit(&encoder, false);
}
int main(void) { check_mode(false); check_mode(true); }
''', ['src/encoder/encoder.c', 'src/replay_buffer/replay_buffer.c',
      'src/replay_buffer/replay_buffer_ram.c', 'src/utils.c', 'src/log.c'],
            ['libavformat', 'libavcodec', 'libavutil', 'libavfilter', 'libdrm', 'x11', 'xrandr'])

    def test_stock_literal_selector_and_exclusive_overflow_routing(self):
        result = self.fixture(r'''
#pragma GCC diagnostic push
#pragma GCC diagnostic ignored "-Wunused-variable"
#include "ENGINE_SOURCE/src/pipewire_audio.c"
#pragma GCC diagnostic pop
#include <assert.h>
int main(void) {
    gsr_pipewire_audio_requested_output outputs[64];
    gsr_pipewire_audio_requested_link stems[64];
    char names[64][16];
    for(size_t i = 0; i < 64; ++i) {
        snprintf(names[i], sizeof(names[i]), "App%zu", i);
        outputs[i] = (gsr_pipewire_audio_requested_output){ .name = names[i] };
        stems[i] = (gsr_pipewire_audio_requested_link){ .active = true, .num_outputs = 1,
            .outputs = &outputs[i], .route = GSR_DYNAMIC_AUDIO_ROUTE_STEM };
    }

    gsr_pipewire_audio self = {.requested_links = stems, .num_requested_links = 64, .num_active_stems = 63};
    gsr_pipewire_audio_requested_link remainder = {.active = true, .route = GSR_DYNAMIC_AUDIO_ROUTE_REMAINDER};
    gsr_pipewire_audio_node node = {.name = "aPP12", .is_application = true};
    assert(gsr_pipewire_audio_should_link(&self, &stems[12], &node));
    assert(!gsr_pipewire_audio_should_link(&self, &remainder, &node));

    node.name = "Overflow";
    assert(!gsr_pipewire_audio_should_link(&self, &remainder, &node));
    ++self.num_active_stems;
    assert(gsr_pipewire_audio_should_link(&self, &remainder, &node));
    for(size_t i = 0; i < 64; ++i)
        assert(!gsr_pipewire_audio_should_link(&self, &stems[i], &node));
    gsr_pipewire_audio_report_overflow(&self, node.name, false);
    gsr_pipewire_audio_report_overflow(&self, "overflow", false); /* same identity on reconnect */
    gsr_pipewire_audio_report_overflow(&self, "Another", false);
    assert(self.num_overflow_apps == 2);
    for(size_t i = 0; i < self.num_overflow_apps; ++i) free(self.overflow_apps[i]);
    free(self.overflow_apps);
    node.name = "app12";
    assert(!gsr_pipewire_audio_should_link(&self, &remainder, &node));
    node.is_application = false;
    assert(gsr_pipewire_audio_should_link(&self, &remainder, &node));
    node.is_virtual = true;
    assert(!gsr_pipewire_audio_should_link(&self, &remainder, &node));

    gsr_pipewire_audio_requested_output literal = {.name = "__shadowless_unassigned__"};
    gsr_pipewire_audio_requested_link stock = {.active = true, .num_outputs = 1, .outputs = &literal};
    gsr_pipewire_audio_node stock_node = {.name = literal.name, .is_application = true};
    assert(gsr_pipewire_audio_should_link(&self, &stock, &stock_node));
    stock_node.is_application = false;
    assert(!gsr_pipewire_audio_should_link(&self, &stock, &stock_node));

    /* An ordinary metadata refresh retains the stock link identity. */
    stock_node.id = 50;
    stock_node.name = strdup("Original");
    stock_node.is_application = true;
    gsr_pipewire_audio registry = {.running = true, .stream_nodes = &stock_node, .num_stream_nodes = 1};
    gsr_pipewire_audio_node_binding binding = {.self = &registry, .node_id = 50};
    struct spa_dict_item properties[] = {
        {PW_KEY_NODE_NAME, "Renamed"},
        {PW_KEY_MEDIA_CLASS, "Stream/Output/Audio"}
    };
    struct spa_dict props = SPA_DICT_INIT_ARRAY(properties);
    struct pw_node_info info = {.props = &props};
    on_node_info_cb(&binding, &info);
    assert(!strcmp(stock_node.name, "Original") && stock_node.is_application);
    registry.dynamic_audio = true;
    on_node_info_cb(&binding, &info);
    assert(!strcmp(stock_node.name, "Renamed") && !stock_node.is_application);
    free(stock_node.name);

    /* A repeated registry notification must find the already pending port pair. */
    gsr_pipewire_audio_owned_link pending = {.output_port_id = 100, .input_port_id = 101};
    registry.owned_links = &pending;
    registry.num_owned_links = 1;
    gsr_pipewire_audio_port output = {.id = 100}, input = {.id = 101};
    gsr_pipewire_audio_establish_owned_link(&registry, &output, &input);
    assert(registry.num_owned_links == 1);
}
''', ['src/utils.c', 'src/log.c'], ['libpipewire-0.3', 'libdrm', 'x11', 'xrandr', 'libavutil'])
        prefix = "gsr info: shadowless-audio-overflow: "
        self.assertEqual([json.loads(line.removeprefix(prefix)) for line in result.stderr.splitlines()],
                         [{"name": "Overflow"}, {"name": "Another"}])

    def test_invalid_apps_do_not_hide_valid_apps_in_discovery(self):
        result = self.fixture(r'''
#define GSR_APP_AUDIO
#include "ENGINE_SOURCE/src/recorder/recorder.c"

int main(void) {
    gsr_recorder *recorder = calloc(1, sizeof(*recorder)); assert(recorder);
    recorder_app_snapshot known = {0};
    char candidate[GSR_AUDIO_INPUT_NAME_MAX_SIZE] = {0};
    char long_name[GSR_AUDIO_INPUT_NAME_MAX_SIZE + 1];
    memset(long_name, 'x', sizeof(long_name) - 1); long_name[sizeof(long_name) - 1] = 0;
    recorder_app_scan scan = {recorder, &known, candidate};
    assert(recorder_select_app(NULL, &scan));
    assert(recorder_select_app(long_name, &scan));
    assert(recorder_select_app(long_name, &scan));
    assert(!recorder_select_app("Usable", &scan));
    assert(!strcmp(candidate, "Usable"));
    for(size_t i = 0; i < GSR_MAX_DYNAMIC_AUDIO_APPS; ++i)
        assert(recorder_copy_app("registered", &known));
    assert(recorder_select_app("65th", &scan));
    assert(!strcmp(candidate, "Usable"));
    while(recorder->failed_apps) {
        recorder_failed_app *app = recorder->failed_apps;
        recorder->failed_apps = app->next;
        free(app);
    }
    free(recorder);
}
''', ['src/log.c', 'src/json.c'], ['libavformat', 'libavcodec', 'libavutil', 'libavfilter', 'libdrm', 'libpipewire-0.3'])
        prefix = "gsr info: shadowless-audio-app-failed: "
        self.assertEqual([json.loads(line.removeprefix(prefix)) for line in result.stderr.splitlines()],
                         [{"name": "", "reason": "invalid-name"},
                          {"name": "x" * 256, "reason": "invalid-name"}])

    def test_late_stem_pause_offset_and_registration_rollback(self):
        result = self.fixture(r'''
#define GSR_APP_AUDIO
#include "ENGINE_SOURCE/src/recorder/recorder.c"

static double now;
static bool start_fails;
static int closes, starts;
double clock_get_monotonic_seconds(void) { return now; }
void gsr_audio_capture_lock_filter(gsr_audio_capture *capture) {}
void gsr_audio_capture_unlock_filter(gsr_audio_capture *capture) {}
bool gsr_audio_capture_add_track(gsr_audio_capture *capture, const gsr_audio_track *track) {
    gsr_audio_track *stored = malloc(sizeof(*stored)); assert(stored);
    *stored = *track;
    capture->tracks[capture->num_tracks++] = stored;
    return true;
}
int gsr_audio_capture_start_track(gsr_audio_capture *capture, gsr_audio_track *track) {
    ++starts;
    return start_fails ? GSR_ERROR_GENERIC : GSR_ERROR_OK;
}
void gsr_audio_track_deinit(gsr_audio_track *track) {
    assert(track->start_cancelled);
    ++closes;
}
AVStream *create_stream(AVFormatContext *format, AVCodecContext *codec) {
    return avformat_new_stream(format, NULL);
}
size_t gsr_encoder_add_recording_destination(gsr_encoder *encoder, AVCodecContext *codec,
    AVFormatContext *format, AVStream *stream, int64_t pts) {
    assert(0); return (size_t)-1;
}

int main(void) {
    now = 10.0;
    gsr_recording_clock *clock = gsr_recording_clock_create();
    gsr_recorder *recorder = calloc(1, sizeof(*recorder)); assert(clock && recorder);
    gsr_audio_track *tracks[2];
    recorder->audio_capture.tracks = tracks;
    recorder->recording_clock = clock;
    recorder->record_start_time = gsr_recording_clock_get_start_time(clock);
    recorder->audio_started = true;
    now = 12.0;
    gsr_recording_clock_set_paused(clock, true);
    now = 37.0;
    recorder_sample_audio_discovery_clock(recorder);

    AVCodecContext codec = {.sample_rate = 48000, .frame_size = 1024};
    AVFrame frame = {.pts = -512};
    gsr_audio_device_capture device = {.frame = &frame};
    gsr_audio_track track = {.codec_context = &codec, .pts = -512, .dynamic_source = true,
        .audio_devices = &device, .num_audio_devices = 1, .application_name = "Paused app"};
    recorder_register_app(recorder, &track);
    assert(recorder->audio_capture.num_tracks == 1);
    assert(tracks[0]->initial_frames == 93 && tracks[0]->pts == 94720 && frame.pts == 94720);

    track = (gsr_audio_track){.codec_context = &codec, .dynamic_source = true, .application_name = "Thread app"};
    start_fails = true;
    recorder_register_app(recorder, &track);
    assert(recorder->audio_capture.num_tracks == 1 && closes == 1 && starts == 2);

    track = (gsr_audio_track){.codec_context = &codec, .dynamic_source = true, .application_name = "Spool app"};
    start_fails = false;
    recorder->spooling = true;
    /* A relative nonexistent subdirectory of the fixture's private temporary directory. */
    strcpy(recorder->spool_directory, "missing/spool");
    recorder_register_app(recorder, &track);
    assert(recorder->audio_capture.num_tracks == 2 && closes == 1 && starts == 3);
    assert(!recorder->num_spools && recorder->spool_failed);
    assert(gsr_audio_inventory_has_omissions(&recorder->recording_inventory));
    assert(!recorder_app_failed(recorder, "Spool app"));
    free(tracks[0]);
    free(tracks[1]);
    while(recorder->failed_apps) {
        recorder_failed_app *app = recorder->failed_apps;
        recorder->failed_apps = app->next;
        free(app);
    }
    gsr_recording_clock_destroy(clock);
    free(recorder);
}
''', ['src/log.c', 'src/recorder/recording_clock.c'],
            ['libavformat', 'libavcodec', 'libavutil', 'libavfilter', 'libdrm', 'libpipewire-0.3'])
        prefix = "gsr info: shadowless-audio-app-failed: "
        self.assertEqual([json.loads(line.removeprefix(prefix)) for line in result.stderr.splitlines()
                          if line.startswith(prefix)],
                         [{"name": "Thread app", "reason": "thread-start"}])

    def test_terminal_save_result_controls_deferred_stop_reply(self):
        self.fixture(r'''
#define main recorder_main
#include "ENGINE_SOURCE/src/cli/main.c"
#undef main
#include <assert.h>

static bool success;
static const char *path;
void gsr_ipc_complete_request(gsr_ipc *self, gsr_ipc_deferred_request_type type, bool saved, const char *file) {
    assert(type == GSR_IPC_DEFERRED_REQUEST_STOP);
    success = saved; path = file;
}

int main(void) {
    gsr_recorder_settings settings = {.filename = "recording.mkv"};
    complete_stop_request(NULL, &settings, GSR_ERROR_OK);
    assert(success && !strcmp(path, settings.filename));
    complete_stop_request(NULL, &settings, GSR_ERROR_CAPTURE_FAILED);
    assert(!success && !path);
    settings.is_replaying = true;
    complete_stop_request(NULL, &settings, GSR_ERROR_OK);
    assert(success && !path);
    complete_stop_request(NULL, &settings, GSR_ERROR_CAPTURE_FAILED);
    assert(!success && !path);
}
''', [], ['libavformat', 'libavcodec', 'libavutil', 'libavfilter', 'libdrm', 'x11', 'xrandr'])

    def test_deferred_replay_error_keeps_the_recorder_reason(self):
        self.fixture(r'''
#include <sys/socket.h>
#include <unistd.h>
static ssize_t fixture_send(int fd, const void *data, size_t size, int flags) {
    return write(fd, data, size);
}
#define send fixture_send
#include "ENGINE_SOURCE/src/cli/ipc.c"
#undef send
#include <assert.h>
int main(void) {
    int sockets[2];
    assert(socketpair(AF_UNIX, SOCK_STREAM, 0, sockets) == 0);
    gsr_ipc *ipc = calloc(1, sizeof(*ipc));
    assert(ipc && pipe(ipc->wakeup_pipe) == 0);
    ipc->initialized = true;
    assert(pthread_mutex_init(&ipc->deferred_requests_mutex, NULL) == 0);
    ipc->num_clients = 1;
    ipc->clients[0].fd = sockets[0];
    assert(ipc_set_deferred_request_pending(ipc, GSR_IPC_DEFERRED_REQUEST_SAVE_REPLAY, sockets[0], 42));
    gsr_ipc_complete_request(ipc, GSR_IPC_DEFERRED_REQUEST_SAVE_REPLAY, false,
        "Replay audio is incomplete: PipeWire routes (router-disconnected)");
    ipc_send_completed_request_replies(ipc);
    char reply[1024] = {0};
    assert(read(sockets[1], reply, sizeof(reply) - 1) > 0);
    assert(!strcmp(reply, "{\"id\":42,\"result\":\"error\","
        "\"data\":\"Replay audio is incomplete: PipeWire routes (router-disconnected)\"}\n"));
    close(sockets[0]);
    close(sockets[1]);
    close(ipc->wakeup_pipe[0]);
    close(ipc->wakeup_pipe[1]);
    pthread_mutex_destroy(&ipc->deferred_requests_mutex);
    free(ipc);
}
''', ['src/log.c', 'src/json.c'], ['libavutil', 'libdrm', 'x11', 'xrandr'])

    @unittest.skipUnless(shutil.which("ffmpeg"), "FFmpeg required")
    def test_manifest_lifecycle_and_failed_replace_preserves_inputs(self):
        source = r'''
#define GSR_APP_AUDIO
#include <errno.h>
#include <stdio.h>
static int fixture_rename(const char *from, const char *to);
#define rename fixture_rename
#include "ENGINE_SOURCE/src/recorder/recorder.c"
#undef rename

static bool fail_rename;
static int fixture_rename(const char *from, const char *to) {
    if(fail_rename) { errno = ENOSPC; return -1; }
    return rename(from, to);
}

gsr_replay_buffer *gsr_replay_buffer_disk_create(const char *directory, double duration) {
    assert(0); return NULL;
}

static void show_manifest(gsr_recorder *recorder) {
    char path[PATH_MAX], line[PATH_MAX];
    assert(recorder_manifest_path(path, sizeof(path), recorder->spool_directory, "manifest.json"));
    FILE *file = fopen(path, "rb"); assert(file);
    assert(fgets(line, sizeof(line), file));
    fputs(line, stdout); fclose(file);
}

int main(int argc, char **argv) {
    assert(setenv("SHADOWLESS_AUDIO_SPOOL_DIR", argv[1], 1) == 0);
    gsr_recorder *recorder = calloc(1, sizeof(*recorder)); assert(recorder);
    recorder->dynamic_audio = true;
    recorder->settings.is_replaying = true;
    assert(gsr_encoder_init(&recorder->encoder, GSR_REPLAY_STORAGE_RAM, 0, 0, NULL, true));
    assert(recorder_begin_audio_spools(recorder));
    assert(strstr(recorder->spool_directory, "/shadowless-audio-"));
    assert(strlen(strrchr(recorder->spool_directory, '/')) == strlen("/shadowless-audio-XXXXXX"));
    show_manifest(recorder);

    const AVCodec *pcm = avcodec_find_encoder(AV_CODEC_ID_PCM_S16LE);
    AVCodecContext *codec = avcodec_alloc_context3(pcm);
    codec->sample_fmt = AV_SAMPLE_FMT_S16; codec->sample_rate = 48000;
    codec->time_base = (AVRational){1,48000};
    av_channel_layout_default(&codec->ch_layout, 2);
    assert(avcodec_open2(codec, pcm, NULL) == 0);
    gsr_audio_track track = {.codec_context = codec, .dynamic_source = true, .initial_frames = 5,
        .application_name = "A\"B", .name = "Game: A\"B", .game = true};
    codec->frame_size = 480;
    assert(recorder_start_audio_spool(recorder, &track));
    show_manifest(recorder);
    recorder_set_spool_base(recorder, argv[2], 1);
    recorder->recording_origin_known = true;
    recorder->recording_origin_us = 20000;
    recorder_update_spool_manifest(recorder);
    show_manifest(recorder);

    AVFrame *frame = av_frame_alloc();
    frame->format = codec->sample_fmt; frame->sample_rate = codec->sample_rate;
    frame->nb_samples = 480; frame->pts = 2400;
    av_channel_layout_copy(&frame->ch_layout, &codec->ch_layout);
    assert(av_frame_get_buffer(frame, 0) == 0);
    memset(frame->data[0], 0, 480 * 4);
    assert(avcodec_send_frame(codec, frame) == 0);
    gsr_encoder_receive_packets(&recorder->encoder, codec, frame->pts, 1);

    const bool base_write_failed = strcmp(argv[3], "base-write-fail") == 0;
    fail_rename = strcmp(argv[3], "manifest-fail") == 0;
    if(fail_rename) strcpy(track.name, "New and unwritten");
    if(base_write_failed) {
        /* Inject a sticky write error on a base destination with a healthy trailer and close. */
        AVFormatContext *base_output = NULL;
        assert(avformat_alloc_output_context2(&base_output, NULL, "matroska", "partial.mkv") >= 0);
        AVStream *stream = create_stream(base_output, codec);
        assert(stream && avcodec_parameters_from_context(stream->codecpar, codec) >= 0);
        assert(avio_open(&base_output->pb, "partial.mkv", AVIO_FLAG_WRITE) >= 0);
        assert(avformat_write_header(base_output, NULL) >= 0);
        assert(gsr_encoder_add_recording_destination(&recorder->encoder, codec, base_output, stream, 0) != (size_t)-1);
        recorder->encoder.recording_destinations[1].write_failed = true;
        recorder->settings.filename = argv[2];
        recorder->av_format_context = base_output;
        assert(!recorder_finish_continuous_output(recorder));
        assert(!base_output->pb);
        avformat_free_context(base_output);
    } else {
        assert(recorder_finish_audio_spools(recorder, argv[2]) == !fail_rename);
        assert(recorder_poll_audio_finalizer(recorder, true, false));
    }
    assert(recorder->spool_failed == (fail_rename || base_write_failed));
    show_manifest(recorder);
    assert(access(recorder->spools[0].path, F_OK) == 0);
    assert(access(argv[2], F_OK) == 0);
    av_frame_free(&frame); avcodec_free_context(&codec);
    gsr_encoder_deinit(&recorder->encoder, false);
    free(recorder);
}
'''
        for mode in ("success", "manifest-fail", "base-write-fail"):
            with self.subTest(mode=mode), tempfile.TemporaryDirectory() as directory:
                base = Path(directory) / 'base "quoted".mkv'
                subprocess.run(["ffmpeg", "-v", "error", "-nostdin", "-f", "lavfi", "-i",
                                "color=size=32x32:rate=25:duration=1", "-c:v", "mpeg4",
                                "-bf", "0", "-threads", "1", str(base)], check=True)
                original = base.read_bytes()
                result = self.fixture(source, ['src/encoder/encoder.c', 'src/recorder/muxer.c', 'src/ffmpeg_utils.c',
                                               'src/replay_buffer/replay_buffer.c', 'src/replay_buffer/replay_buffer_ram.c',
                                               'src/utils.c', 'src/log.c'],
                                      ['libavformat', 'libavcodec', 'libavutil', 'libavfilter',
                                       'libdrm', 'libpipewire-0.3', 'x11', 'xrandr'], str(base), mode)
                start, registered, named, terminal = map(json.loads, result.stdout.splitlines())
                self.assertEqual(start, {"version": 1, "base": None, "origin_us": None, "stems": []})
                self.assertEqual(registered["stems"], [
                    {"index": 0, "file": "0.mkv", "kind": "app", "name": 'Game: A"B', "app": 'A"B',
                     "game": True, "stream_index": 1, "first_audio_frame_us": 50000}])
                self.assertEqual(named, {**registered, "base": str(base), "origin_us": 20000})
                self.assertEqual(terminal, named)
                prefix = "gsr info: shadowless-audio-finalized: "
                finalized = [json.loads(line.removeprefix(prefix)) for line in result.stderr.splitlines()
                             if line.startswith(prefix)]
                if mode != "success":
                    self.assertEqual(base.read_bytes(), original)
                    self.assertEqual(finalized, [])
                else:
                    self.assertEqual(finalized, [{"path": str(base), "streams": 2}])
                    self.assertNotEqual(base.read_bytes(), original)

    def test_stock_device_and_app_link_to_the_same_private_input(self):
        self.fixture(r'''
#define GSR_APP_AUDIO
#include "ENGINE_SOURCE/src/recorder/audio_capture.c"
#include <assert.h>

static char opened_input[64];
static unsigned opens, device_links, app_links;

int sound_device_get_by_name(SoundDevice *device, const char *node, const char *name,
    const char *description, unsigned int channels, unsigned int frame_size, gsr_audio_format format) {
    assert(!name[0]);
    snprintf(opened_input, sizeof(opened_input), "%s", node);
    ++opens;
    return 0;
}
void sound_device_close(SoundDevice *device) {}
bool gsr_pipewire_audio_add_link_from_sources_to_stream(gsr_pipewire_audio *self, const char **names,
    int count, const char *input) {
    assert(!strcmp(input, opened_input) && count == 1 && !strcmp(names[0], "default_output"));
    ++device_links;
    return true;
}
bool gsr_pipewire_audio_add_link_from_apps_to_stream(gsr_pipewire_audio *self, const char **names,
    int count, const char *input) {
    assert(!strcmp(input, opened_input) && count == 1 && !strcmp(names[0], "Browser"));
    ++app_links;
    return true;
}
bool gsr_pipewire_audio_add_link_from_apps_to_stream_inverted(gsr_pipewire_audio *self, const char **names,
    int count, const char *input) { assert(0); return false; }
bool gsr_pipewire_audio_stage_route(gsr_pipewire_audio *self, gsr_dynamic_audio_route route,
    const char *app, const char *input) { assert(0); return false; }
void gsr_pipewire_audio_activate_route(gsr_pipewire_audio *self, const char *input) { assert(0); }
void gsr_pipewire_audio_remove_route(gsr_pipewire_audio *self, const char *input) { assert(0); }

int main(void) {
    gsr_audio_input sources[] = {
        {.type = GSR_AUDIO_INPUT_TYPE_DEVICE, .name = "default_output"},
        {.type = GSR_AUDIO_INPUT_TYPE_APPLICATION, .name = "Browser"}
    };
    gsr_merged_audio_inputs inputs = {.num_items = 2, .items = sources};
    gsr_audio_track track = {0};
    AVCodecContext codec = {.sample_rate = 48000, .sample_fmt = AV_SAMPLE_FMT_S16, .frame_size = 1024};
    av_channel_layout_default(&codec.ch_layout, 2);
    assert(gsr_audio_track_init_application_input(&track, &inputs, &codec, 2, 0, NULL, NULL, false, false) == GSR_ERROR_OK);
    assert(opens == 1 && device_links == 1 && app_links == 1 && track.num_audio_devices == 1);
    gsr_audio_track_deinit(&track);
}
''', ['src/recorder/audio_codec.c', 'src/recorder/audio_input.c', 'src/ffmpeg_utils.c', 'src/utils.c', 'src/log.c'],
            ['libavformat', 'libavcodec', 'libavutil', 'libavfilter', 'libswresample',
             'libpipewire-0.3', 'libdrm', 'x11', 'xrandr'])
