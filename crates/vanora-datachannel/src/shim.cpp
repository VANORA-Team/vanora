// Fills libdatachannel's configuration struct in C++, where the header defines
// it, so that Rust never has to repeat a layout that changes between releases,
// and coordinates process-exit cleanup before C++ static destructors run.

#include <cstdlib>
#include <mutex>
#include <rtc/rtc.h>

namespace {
std::once_flag atexit_registered;
void (*join_deletes_hook)() = nullptr;

void at_exit_cleanup() {
	if (join_deletes_hook)
		join_deletes_hook();
	rtcCleanup();
}
} // namespace

extern "C" void vanora_rtc_register_atexit(void (*join_deletes)()) {
	std::call_once(atexit_registered, [join_deletes] {
		join_deletes_hook = join_deletes;
		std::atexit(at_exit_cleanup);
	});
}

extern "C" int vanora_rtc_create(const char *stun_url, const char *bind_address,
                                 int max_message_size) {
	rtcConfiguration config{};
	config.iceServers = &stun_url;
	config.iceServersCount = stun_url ? 1 : 0;
	config.bindAddress = bind_address;
	config.maxMessageSize = max_message_size;
	return rtcCreatePeerConnection(&config);
}
