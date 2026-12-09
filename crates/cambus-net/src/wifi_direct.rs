use std::sync::{Arc, Mutex};

use tracing::{debug, info, warn};
use windows::core::HSTRING;
use windows::Devices::Enumeration::{
    DeviceInformationCustomPairing, DeviceInformationPairing, DevicePairingKinds,
    DevicePairingRequestedEventArgs,
};
use windows::Devices::WiFiDirect::{
    WiFiDirectAdvertisementListenStateDiscoverability, WiFiDirectAdvertisementPublisher,
    WiFiDirectAdvertisementPublisherStatus, WiFiDirectAdvertisementPublisherStatusChangedEventArgs,
    WiFiDirectConfigurationMethod, WiFiDirectConnectionListener, WiFiDirectConnectionParameters,
    WiFiDirectConnectionRequestedEventArgs, WiFiDirectDevice,
};
use windows::Foundation::{EventRegistrationToken, TypedEventHandler};
use windows::Security::Credentials::PasswordCredential;
use windows::Win32::Foundation::RPC_E_CHANGED_MODE;
use windows::Win32::System::WinRT::{RoInitialize, RO_INIT_MULTITHREADED};

use crate::link_engine::{check_wlan_concurrency, WfdConcurrencyDecision};
use crate::NetError;

#[derive(Debug, Clone)]
pub struct WifiDirectConfig {
    /// Group Owner Intent (0..=15). 15 prefers this laptop as GO (recommended on AC power).
    pub group_owner_intent: i16,
    /// Optional legacy SSID/passphrase for fallback interop.
    pub legacy_ssid: Option<String>,
    pub legacy_passphrase: Option<String>,
    /// Optional PIN when `DevicePairingKinds::ProvidePin` is requested.
    pub pairing_pin: Option<String>,
    /// If false (default), refuses to start WFD if WLAN concurrency check warns STA internet would drop.
    pub bypass_concurrency_gate: bool,
}

impl Default for WifiDirectConfig {
    fn default() -> Self {
        Self {
            group_owner_intent: 15,
            legacy_ssid: None,
            legacy_passphrase: None,
            pairing_pin: None,
            bypass_concurrency_gate: false,
        }
    }
}

#[derive(Debug, Clone)]
pub struct WifiDirectInboundEvent {
    pub device_id: String,
    pub device_name: String,
    pub paired: bool,
}

/// Ensures WinRT MTA is initialized on the current thread (ignoring `RPC_E_CHANGED_MODE`).
pub fn ensure_winrt_initialized() -> Result<(), NetError> {
    let hr = unsafe { RoInitialize(RO_INIT_MULTITHREADED) };
    match hr {
        Ok(()) => Ok(()),
        Err(e) if e.code() == RPC_E_CHANGED_MODE => Ok(()),
        Err(e) => Err(NetError::Windows {
            context: "RoInitialize(RO_INIT_MULTITHREADED)",
            source: e,
        }),
    }
}

/// Registers process-wide headless inbound pairing for `ConfirmOnly | ProvidePin` via
/// `DeviceInformationPairing::TryRegisterForAllInboundPairingRequests` so Windows 10
/// does not pop interactive OS consent/PIN dialogs.
pub fn register_headless_custom_pairing() -> Result<bool, NetError> {
    ensure_winrt_initialized()?;
    let kinds = DevicePairingKinds::ConfirmOnly | DevicePairingKinds::ProvidePin;
    DeviceInformationPairing::TryRegisterForAllInboundPairingRequests(kinds).map_err(|e| {
        NetError::Windows {
            context: "DeviceInformationPairing::TryRegisterForAllInboundPairingRequests",
            source: e,
        }
    })
}

/// Headless Windows 10 Wi-Fi Direct publisher & connection listener using
/// `WiFiDirectAdvertisementPublisher` + `DeviceInformationCustomPairing`.
pub struct WifiDirectPublisher {
    publisher: WiFiDirectAdvertisementPublisher,
    listener: WiFiDirectConnectionListener,
    status_token: Option<EventRegistrationToken>,
    conn_token: Option<EventRegistrationToken>,
    inbound_events: Arc<Mutex<Vec<WifiDirectInboundEvent>>>,
    config: WifiDirectConfig,
}

impl WifiDirectPublisher {
    /// Starts WinRT Wi-Fi Direct advertisement & headless custom pairing **only** if
    /// `check_wlan_concurrency()` confirms active STA internet will not be dropped
    /// (unless `config.bypass_concurrency_gate` is `true`).
    pub fn start(config: WifiDirectConfig) -> Result<Self, NetError> {
        ensure_winrt_initialized()?;

        if !config.bypass_concurrency_gate {
            let report = check_wlan_concurrency();
            if let WfdConcurrencyDecision::BlockedWouldDropSta { reason } = &report.decision {
                return Err(NetError::WfdStaConflict(reason.clone()));
            }
            if let WfdConcurrencyDecision::AllowedConcurrent { note, .. } = &report.decision {
                info!("Wi-Fi Direct concurrency check passed: {note}");
            }
        }

        let _ = register_headless_custom_pairing().map_err(|e| {
            warn!("TryRegisterForAllInboundPairingRequests returned error: {e}");
            e
        });

        let publisher = WiFiDirectAdvertisementPublisher::new().map_err(|e| NetError::Windows {
            context: "WiFiDirectAdvertisementPublisher::new",
            source: e,
        })?;

        let adv = publisher.Advertisement().map_err(|e| NetError::Windows {
            context: "WiFiDirectAdvertisementPublisher::Advertisement",
            source: e,
        })?;

        adv.SetListenStateDiscoverability(
            WiFiDirectAdvertisementListenStateDiscoverability::Intensive,
        )
        .map_err(|e| NetError::Windows {
            context: "SetListenStateDiscoverability",
            source: e,
        })?;

        adv.SetIsAutonomousGroupOwnerEnabled(config.group_owner_intent >= 15)
            .map_err(|e| NetError::Windows {
                context: "SetIsAutonomousGroupOwnerEnabled",
                source: e,
            })?;

        if let Ok(methods) = adv.SupportedConfigurationMethods() {
            let _ = methods.Clear();
            let _ = methods.Append(WiFiDirectConfigurationMethod::PushButton);
            let _ = methods.Append(WiFiDirectConfigurationMethod::ProvidePin);
            let _ = methods.Append(WiFiDirectConfigurationMethod::DisplayPin);
        }

        if let (Some(ssid), Some(pass)) = (&config.legacy_ssid, &config.legacy_passphrase) {
            if let Ok(legacy) = adv.LegacySettings() {
                let _ = legacy.SetIsEnabled(true);
                let _ = legacy.SetSsid(&HSTRING::from(ssid.as_str()));
                if let Ok(cred) = PasswordCredential::CreatePasswordCredential(
                    &HSTRING::from("CamBus"),
                    &HSTRING::from("CamBus"),
                    &HSTRING::from(pass.as_str()),
                ) {
                    let _ = legacy.SetPassphrase(&cred);
                }
            }
        }

        let status_token = publisher
            .StatusChanged(&TypedEventHandler::<
                WiFiDirectAdvertisementPublisher,
                WiFiDirectAdvertisementPublisherStatusChangedEventArgs,
            >::new(|_sender, args| {
                if let Some(args) = args.as_ref() {
                    let status = args.Status().unwrap_or(WiFiDirectAdvertisementPublisherStatus::Aborted);
                    let err = args.Error();
                    debug!("WiFiDirectPublisher status={status:?} err={err:?}");
                }
                Ok(())
            }))
            .ok();

        let listener = WiFiDirectConnectionListener::new().map_err(|e| NetError::Windows {
            context: "WiFiDirectConnectionListener::new",
            source: e,
        })?;

        let inbound_events = Arc::new(Mutex::new(Vec::new()));
        let events_ref = Arc::clone(&inbound_events);
        let go_intent = config.group_owner_intent;
        let pin_opt = config.pairing_pin.clone();

        let conn_token = listener
            .ConnectionRequested(&TypedEventHandler::<
                WiFiDirectConnectionListener,
                WiFiDirectConnectionRequestedEventArgs,
            >::new(move |_sender, args| {
                if let Some(args) = args.as_ref() {
                    if let Ok(req) = args.GetConnectionRequest() {
                        if let Ok(dev_info) = req.DeviceInformation() {
                            let dev_id = dev_info.Id().map(|s| s.to_string()).unwrap_or_default();
                            let dev_name = dev_info.Name().map(|s| s.to_string()).unwrap_or_default();
                            let mut paired = false;

                            if let Ok(pairing) = dev_info.Pairing() {
                                paired = pairing.IsPaired().unwrap_or(false);
                                if !paired {
                                    if let Ok(custom) = pairing.Custom() {
                                        let pin_clone = pin_opt.clone();
                                        let _ = custom.PairingRequested(&TypedEventHandler::<
                                            DeviceInformationCustomPairing,
                                            DevicePairingRequestedEventArgs,
                                        >::new(move |_c, pair_args| {
                                            if let Some(pa) = pair_args.as_ref() {
                                                match pa.PairingKind() {
                                                    Ok(DevicePairingKinds::ProvidePin) => {
                                                        if let Some(pin) = &pin_clone {
                                                            let _ = pa.AcceptWithPin(&HSTRING::from(pin.as_str()));
                                                        } else {
                                                            let _ = pa.Accept();
                                                        }
                                                    }
                                                    _ => {
                                                        let _ = pa.Accept();
                                                    }
                                                }
                                            }
                                            Ok(())
                                        }));
                                        let _ = custom.PairAsync(
                                            DevicePairingKinds::ConfirmOnly | DevicePairingKinds::ProvidePin,
                                        );
                                    }
                                }
                            }

                            if let Ok(conn_params) = WiFiDirectConnectionParameters::new() {
                                let _ = conn_params.SetGroupOwnerIntent(go_intent);
                                if let Ok(op) = WiFiDirectDevice::FromIdAsync2(&HSTRING::from(dev_id.as_str()), &conn_params) {
                                    let _ = op;
                                }
                            }

                            if let Ok(mut guard) = events_ref.lock() {
                                guard.push(WifiDirectInboundEvent {
                                    device_id: dev_id,
                                    device_name: dev_name,
                                    paired,
                                });
                            }
                        }
                    }
                }
                Ok(())
            }))
            .ok();

        publisher.Start().map_err(|e| NetError::Windows {
            context: "WiFiDirectAdvertisementPublisher::Start",
            source: e,
        })?;

        Ok(Self {
            publisher,
            listener,
            status_token,
            conn_token,
            inbound_events,
            config,
        })
    }

    pub fn status(&self) -> Result<WiFiDirectAdvertisementPublisherStatus, NetError> {
        self.publisher.Status().map_err(|e| NetError::Windows {
            context: "WiFiDirectAdvertisementPublisher::Status",
            source: e,
        })
    }

    pub fn group_owner_intent(&self) -> i16 {
        self.config.group_owner_intent
    }

    pub fn drain_inbound_events(&self) -> Vec<WifiDirectInboundEvent> {
        self.inbound_events
            .lock()
            .map(|mut g| std::mem::take(&mut *g))
            .unwrap_or_default()
    }

    pub fn stop(&self) -> Result<(), NetError> {
        self.publisher.Stop().map_err(|e| NetError::Windows {
            context: "WiFiDirectAdvertisementPublisher::Stop",
            source: e,
        })
    }
}

impl Drop for WifiDirectPublisher {
    fn drop(&mut self) {
        if let Some(tok) = self.status_token.take() {
            let _ = self.publisher.RemoveStatusChanged(tok);
        }
        if let Some(tok) = self.conn_token.take() {
            let _ = self.listener.RemoveConnectionRequested(tok);
        }
        let _ = self.publisher.Stop();
    }
}
