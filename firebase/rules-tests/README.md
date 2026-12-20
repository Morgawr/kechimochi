# Firebase Security Rules Tests

Standalone test suite verifying `firestore.rules` and `storage.rules` against the local Firebase Emulators.

## Usage

Install dependencies inside this package (not the repo root):

```bash
npm --prefix firebase/rules-tests install
```

Run the rules tests against the Firestore and Storage emulators:

```bash
firebase emulators:exec --only firestore,storage "npm --prefix firebase/rules-tests test"
```
