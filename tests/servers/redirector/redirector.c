/* SPDX-License-Identifier: GPL-3.0-or-later */
/* A fake RDP server that redirects every client back to itself, for
 * scripts/redirect-check.sh: TLS security only, any user and password accepted, and
 * once a client is active it gets a Server Redirection PDU whose target address is
 * TARGET. A client that follows them all never stops connecting. One line on stdout
 * per connection, sign-in (whether the client sent a password, never what it is) and
 * redirection sent.
 *
 *   redirector PORT CERT.pem KEY.pem TARGET
 *
 * Built against libfreerdp-server3 (pkg-config freerdp-server3). Listens on 127.0.0.1
 * only. */
#include <stdio.h>
#include <stdlib.h>

#include <freerdp/crypto/certificate.h>
#include <freerdp/crypto/privatekey.h>
#include <freerdp/freerdp.h>
#include <freerdp/listener.h>
#include <freerdp/peer.h>
#include <freerdp/redirection.h>
#include <freerdp/settings.h>
#include <winpr/synch.h>
#include <winpr/thread.h>

static const char* cert_file;
static const char* key_file;
static const char* target;
static int connections;

/* Says whether the client sent a password (TLS security: in its Client Info PDU), so
 * the check sees that it still signs in after each redirection. FreeRDP ends the
 * connection without a PostConnect. */
static BOOL on_post_connect(freerdp_peer* client)
{
	const char* pw = freerdp_settings_get_string(client->context->settings, FreeRDP_Password);
	printf("signed in %s a password\n", pw && *pw ? "with" : "without");
	fflush(stdout);
	return TRUE;
}

static BOOL on_activate(freerdp_peer* client)
{
	rdpRedirection* r = redirection_new();
	if (!r)
		return FALSE;
	BOOL ok = redirection_set_flags(r, LB_TARGET_NET_ADDRESS) &&
	          redirection_set_session_id(r, 1) &&
	          redirection_set_string_option(r, LB_TARGET_NET_ADDRESS, target) &&
	          client->SendServerRedirection(client, r);
	redirection_free(r);
	printf("redirection %s\n", ok ? "sent" : "failed");
	fflush(stdout);
	return ok;
}

static DWORD WINAPI serve(LPVOID arg)
{
	freerdp_peer* client = arg;
	printf("connection %d\n", __atomic_add_fetch(&connections, 1, __ATOMIC_SEQ_CST));
	fflush(stdout);
	if (!freerdp_peer_context_new(client))
	{
		freerdp_peer_free(client);
		return 0;
	}
	rdpSettings* s = client->context->settings;
	rdpPrivateKey* key = freerdp_key_new_from_file_enc(key_file, NULL);
	rdpCertificate* cert = freerdp_certificate_new_from_file(cert_file);
	if (key && cert && freerdp_settings_set_pointer_len(s, FreeRDP_RdpServerRsaKey, key, 1) &&
	    freerdp_settings_set_pointer_len(s, FreeRDP_RdpServerCertificate, cert, 1) &&
	    freerdp_settings_set_bool(s, FreeRDP_RdpSecurity, FALSE) &&
	    freerdp_settings_set_bool(s, FreeRDP_TlsSecurity, TRUE) &&
	    freerdp_settings_set_bool(s, FreeRDP_NlaSecurity, FALSE) &&
	    freerdp_settings_set_bool(s, FreeRDP_ExtSecurity, FALSE) &&
	    freerdp_settings_set_uint32(s, FreeRDP_ColorDepth, 32))
	{
		client->PostConnect = on_post_connect;
		client->Activate = on_activate;
		if (client->Initialize(client))
		{
			HANDLE handles[32];
			for (;;)
			{
				DWORD count = client->GetEventHandles(client, handles, 32);
				if (count == 0 ||
				    WaitForMultipleObjects(count, handles, FALSE, 10000) == WAIT_FAILED ||
				    client->CheckFileDescriptor(client) != TRUE)
					break;
			}
			client->Disconnect(client);
		}
	}
	else
	{
		fprintf(stderr, "can't load %s or %s\n", cert_file, key_file);
	}
	freerdp_peer_context_free(client);
	freerdp_peer_free(client);
	return 0;
}

static BOOL accepted(freerdp_listener* listener, freerdp_peer* client)
{
	(void)listener;
	HANDLE thread = CreateThread(NULL, 0, serve, client, 0, NULL);
	if (!thread)
		return FALSE;
	(void)CloseHandle(thread);
	return TRUE;
}

int main(int argc, char** argv)
{
	if (argc != 5)
	{
		fprintf(stderr, "usage: redirector PORT CERT.pem KEY.pem TARGET\n");
		return 2;
	}
	cert_file = argv[2];
	key_file = argv[3];
	target = argv[4];
	freerdp_listener* listener = freerdp_listener_new();
	if (!listener)
		return 1;
	listener->PeerAccepted = accepted;
	if (!listener->Open(listener, "127.0.0.1", (UINT16)atoi(argv[1])))
	{
		fprintf(stderr, "can't listen on 127.0.0.1:%s\n", argv[1]);
		return 1;
	}
	printf("listening\n");
	fflush(stdout);
	HANDLE handles[32];
	for (;;)
	{
		DWORD count = listener->GetEventHandles(listener, handles, 32);
		if (count == 0 || WaitForMultipleObjects(count, handles, FALSE, INFINITE) == WAIT_FAILED ||
		    listener->CheckFileDescriptor(listener) != TRUE)
			break;
	}
	listener->Close(listener);
	freerdp_listener_free(listener);
	return 0;
}
