___INFO___

{
  "type": "TAG",
  "id": "cvt_temp_merchant",
  "name": "merchant",
  "version": 1,
  "description": "Loads the merchant storefront SDK and gates every personal identifier behind Google Consent Mode v2.",
  "containerContexts": ["WEB"]
}

___TEMPLATE_PARAMETERS___

[
  {
    "type": "TEXT",
    "name": "shopId",
    "displayName": "Shop id",
    "simpleValueType": true,
    "valueValidators": [{ "type": "POSITIVE_NUMBER" }],
    "help": "The numeric shop id shown on the Embed &amp; GTM setup screen of your merchant dashboard."
  },
  {
    "type": "TEXT",
    "name": "sdkBaseUrl",
    "displayName": "SDK base URL",
    "simpleValueType": true,
    "defaultValue": "https://cdn.merchant.example.eu",
    "help": "Leave the default unless you serve the SDK from your own CDN."
  },
  {
    "type": "CHECKBOX",
    "name": "readConsentMode",
    "checkboxText": "Read Google Consent Mode v2 before loading the SDK",
    "simpleValueType": true,
    "defaultValue": true,
    "help": "When checked, the SDK only receives a personal identifier after ad_storage and ad_user_data are granted."
  }
]

___SANDBOXED_JS_FOR_WEB_TEMPLATE___

// merchant GTM tag. It injects the readable, unminified sc.js loader and nothing else: the SDK
// reads the published setup from the CDN, so our servers are never needed to render an ad.
const injectScript = require('injectScript');
const queryPermission = require('queryPermission');
const copyFromWindow = require('copyFromWindow');
const setInWindow = require('setInWindow');
const getUrl = require('getUrl');
const log = require('logToConsole');

const shopId = data.shopId;
const baseUrl = (data.sdkBaseUrl || 'https://cdn.merchant.example.eu').replace(/\/+$/, '');

// Google Consent Mode v2: `ad_storage` and `ad_user_data` must both be granted before the SDK may
// treat the visitor as identified. Anything else (missing, `denied`, `unspecified`) is a no.
function personalDataAllowed() {
  if (data.readConsentMode === false) {
    return false;
  }
  const api = copyFromWindow('google_tag_data');
  const consent =
    (api && api.ics && api.ics.entries) ||
    (copyFromWindow('__gpp') && null) ||
    null;
  if (!consent) {
    return false;
  }
  const granted = (name) => {
    const entry = consent[name];
    return entry === true || (entry && entry.status === 'granted');
  };
  return granted('ad_storage') && granted('ad_user_data');
}

const allowed = personalDataAllowed();
setInWindow('__scConsentMode', { ad_storage: allowed, ad_user_data: allowed }, true);

const src = baseUrl + '/sc.js?sc_gtm=1&shop=' + shopId;
if (!queryPermission('inject_script', src, getUrl('pageUrl'))) {
  log('merchant: inject_script is not allowed for ' + src);
  data.gtmOnFailure();
} else {
  injectScript(src, data.gtmOnSuccess, data.gtmOnFailure, src);
}

___WEB_PERMISSIONS___

[
  {
    "instance": {
      "key": { "publicId": "inject_script", "versionId": "1" },
      "param": [
        {
          "key": "urls",
          "value": {
            "type": 2,
            "listItem": [
              { "type": 1, "string": "https://cdn.merchant.example.eu/*" },
              { "type": 1, "string": "https://*.merchant.example.eu/*" }
            ]
          }
        }
      ]
    },
    "clientAnnotations": { "isEditedByUser": true },
    "isRequired": true
  },
  {
    "instance": {
      "key": { "publicId": "access_globals", "versionId": "1" },
      "param": [
        { "key": "keys", "value": { "type": 2, "listItem": [
          { "type": 3, "mapKey": [ { "type": 1, "string": "key" } ], "mapValue": [
            { "type": 1, "string": "key" },
            { "type": 1, "string": "__scConsentMode" }
          ]},
          { "type": 3, "mapKey": [ { "type": 1, "string": "key" } ], "mapValue": [
            { "type": 1, "string": "key" },
            { "type": 1, "string": "google_tag_data" }
          ]}
        ]}}
      ]
    },
    "clientAnnotations": { "isEditedByUser": true },
    "isRequired": true
  },
  {
    "instance": {
      "key": { "publicId": "logging", "versionId": "1" },
      "param": [ { "key": "environments", "value": { "type": 1, "string": "debug" } } ]
    },
    "isRequired": true
  },
  {
    "instance": { "key": { "publicId": "get_url", "versionId": "1" }, "param": [
      { "key": "urlParts", "value": { "type": 1, "string": "specific" } },
      { "key": "queriesAllowed", "value": { "type": 1, "string": "any" } }
    ] },
    "isRequired": true
  }
]

___NOTES___

merchant GTM Community Template.

The tag loads `sc.js` from the CDN and passes the shop id. It reads Google Consent Mode v2
(`ad_storage` and `ad_user_data`) and publishes the outcome on `window.__scConsentMode`, which the SDK
uses as one of its consent adapters: a shopper who has not granted both signals is never identified,
and their events carry `personal_data_eligible: false` upstream.

Nothing else is configured here. Placement markup stays in the page (`<div data-sc-placement="...">`),
so an ad renders from the published setup file even when this tag fails to load.
