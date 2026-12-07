#ifndef RUSTSTREAM_H
#define RUSTSTREAM_H

#ifdef __cplusplus
extern "C" {
#endif

typedef struct RustStreamHandle RustStreamHandle;

RustStreamHandle *ruststream_app_new(const char *data_dir);
char *ruststream_app_state(RustStreamHandle *handle);
char *ruststream_app_dispatch(RustStreamHandle *handle, const char *event_json);
void ruststream_string_free(char *ptr);
void ruststream_app_free(RustStreamHandle *handle);

#ifdef __cplusplus
}
#endif

#endif /* RUSTSTREAM_H */
