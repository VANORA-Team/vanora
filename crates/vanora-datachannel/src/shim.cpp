// Fills libdatachannel's configuration struct in C++, where the header defines
// it, so that Rust never has to repeat a layout that changes between releases.

#include <rtc/rtc.h>

extern "C" int vanora_rtc_create(const char *stun_url, const char *bind_address,
                                 int max_message_size) {
	rtcConfiguration config{};
	config.iceServers = &stun_url;
	config.iceServersCount = stun_url ? 1 : 0;
	config.bindAddress = bind_address;
	config.maxMessageSize = max_message_size;
	return rtcCreatePeerConnection(&config);
}
